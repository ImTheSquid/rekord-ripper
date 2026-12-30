// Unified Rekordbox 3-band waveform, beat-grid, cue, and playhead shader (HLSL SM 5.0).
// 1:1 port of macos/app/Sources/RekordRipper/MetalWaveformView.swift.
// Rekordbox 3-band palette & overlap blend adapted from FizzyApple12/dj-tools (MIT).

struct BeatGPU {
    float timeSec;
    uint  beatNumber;
    uint  barNumber;
    uint  _pad;
};

struct CueGPU {
    float startSec;
    float endSec;
    uint  kind;
    uint  _pad;
};

cbuffer Uniforms : register(b0) {
    float viewportWidth;
    float viewportHeight;
    float topRailPx;
    float backingScale;
    float tMin;
    float tMax;
    float playheadSec;
    float durationSec;
    float visibleDurationSec;
    float waveformFPS;
    uint  totalCols;
    uint  beatCount;
    uint  anchorCount;
    uint  cueCount;
    uint  isOverview;
    float tempCueSec;
};

StructuredBuffer<uint>    cols    : register(t0); // Packed RGBA8 (low, mid, high, pad)
StructuredBuffer<BeatGPU> beats   : register(t1);
StructuredBuffer<float>   anchors : register(t2);
StructuredBuffer<CueGPU>  cues    : register(t3);

struct VSOut {
    float4 position : SV_Position;
    float2 uv       : TEXCOORD0;
};

// Crisp 4x5 pixel font bitmasks (LSB = top-left, 4 cols x 5 rows = 20 bits) for digits 0..9.
static const uint DIGIT_FONT[10] = {
    (0x6u) | (0x9u << 4) | (0x9u << 8) | (0x9u << 12) | (0x6u << 16), // 0
    (0x2u) | (0x3u << 4) | (0x2u << 8) | (0x2u << 12) | (0x7u << 16), // 1
    (0x6u) | (0x9u << 4) | (0x4u << 8) | (0x2u << 12) | (0xFu << 16), // 2
    (0x7u) | (0x8u << 4) | (0x6u << 8) | (0x8u << 12) | (0x7u << 16), // 3
    (0x9u) | (0x9u << 4) | (0xFu << 8) | (0x8u << 12) | (0x8u << 16), // 4
    (0xFu) | (0x1u << 4) | (0x7u << 8) | (0x8u << 12) | (0x7u << 16), // 5
    (0x6u) | (0x1u << 4) | (0x7u << 8) | (0x9u << 12) | (0x6u << 16), // 6
    (0xFu) | (0x8u << 4) | (0x4u << 8) | (0x2u << 12) | (0x2u << 16), // 7
    (0x6u) | (0x9u << 4) | (0x6u << 8) | (0x9u << 12) | (0x6u << 16), // 8
    (0x6u) | (0x9u << 4) | (0xEu << 8) | (0x8u << 12) | (0x6u << 16)  // 9
};

// Exact Rekordbox 7 "Colorful" palette for Hot Cues A..H (slots 1..8).
static const float3 HOT_CUE_COLORS[8] = {
    float3(235.0 / 255.0,  75.0 / 255.0, 113.0 / 255.0), // A #EB4B71
    float3( 98.0 / 255.0, 170.0 / 255.0, 215.0 / 255.0), // B #62AAD7
    float3(140.0 / 255.0, 191.0 / 255.0,  82.0 / 255.0), // C #8CBF52
    float3(162.0 / 255.0, 116.0 / 255.0, 247.0 / 255.0), // D #A274F7
    float3(104.0 / 255.0, 207.0 / 255.0, 120.0 / 255.0), // E #68CF78
    float3(209.0 / 255.0, 107.0 / 255.0,  50.0 / 255.0), // F #D16B32
    float3( 58.0 / 255.0,  89.0 / 255.0, 246.0 / 255.0), // G #3A59F6
    float3(192.0 / 255.0, 176.0 / 255.0,  57.0 / 255.0)  // H #C0B039
};

float3 unpackCol(uint packed) {
    return float3(
        float(packed & 0xFFu),
        float((packed >> 8) & 0xFFu),
        float((packed >> 16) & 0xFFu)
    ) / 255.0;
}

float sampleDigit(uint digit, int gx, int gy) {
    if (digit > 9u || gx < 0 || gx >= 4 || gy < 0 || gy >= 5) return 0.0;
    uint bit = uint(gy * 4 + gx);
    return ((DIGIT_FONT[digit] >> bit) & 1u) != 0u ? 1.0 : 0.0;
}

float sampleBarNumberPoint(uint barNum, float localX, float localY, float cellPx, uint nDigits) {
    int gy = int(floor(localY / cellPx));
    if (gy < 0 || gy >= 5) return 0.0;
    float glyphAdvance = 5.0 * cellPx;
    int slot = int(floor(localX / glyphAdvance));
    if (slot < 0 || uint(slot) >= nDigits) return 0.0;
    int gx = int(floor((localX - float(slot) * glyphAdvance) / cellPx));
    if (gx < 0 || gx >= 4) return 0.0;

    uint div = 1u;
    [unroll(4)]
    for (uint k = 0u; k < 4u; ++k) {
        if (k > uint(slot) && k < nDigits) {
            div *= 10u;
        }
    }
    uint digit = (barNum / div) % 10u;
    return sampleDigit(digit, gx, gy);
}

float sampleBarNumber(uint barNum, float localX, float localY, float cellPx, uint nDigits) {
    float x0 = localX - 0.5;
    float x1 = localX + 0.5;
    float boundary = floor(x1 / cellPx) * cellPx;
    if (boundary > x0 && boundary < x1) {
        float w0 = boundary - x0;
        float w1 = x1 - boundary;
        float s0 = sampleBarNumberPoint(barNum, x0 + 0.5 * w0, localY, cellPx, nDigits);
        float s1 = sampleBarNumberPoint(barNum, boundary + 0.5 * w1, localY, cellPx, nDigits);
        return s0 * w0 + s1 * w1;
    }
    return sampleBarNumberPoint(barNum, localX, localY, cellPx, nDigits);
}

uint countDigits(uint n) {
    if (n >= 1000u) return 4u;
    if (n >= 100u) return 3u;
    if (n >= 10u) return 2u;
    return 1u;
}

uint lowerBoundBeat(uint count, float target) {
    uint lo = 0u;
    uint hi = count;
    while (lo < hi) {
        uint mid = (lo + hi) >> 1;
        if (beats[mid].timeSec < target) {
            lo = mid + 1u;
        } else {
            hi = mid;
        }
    }
    return lo;
}

VSOut waveformVertex(uint vid : SV_VertexID) {
    // Clockwise in D3D11 NDC (+Y up) so default CullMode=BACK never culls the fullscreen triangle.
    float2 pos[3] = {
        float2(-1.0, -1.0),
        float2(-1.0,  3.0),
        float2( 3.0, -1.0)
    };
    VSOut o;
    o.position = float4(pos[vid], 0.0, 1.0);
    o.uv = float2((pos[vid].x + 1.0) * 0.5, (1.0 - pos[vid].y) * 0.5);
    return o;
}

float verticalLineCoverage(float dx, float widthPx) {
    float halfW = 0.5 * widthPx;
    return max(0.0, min(halfW, dx + 0.5) - max(-halfW, dx - 0.5));
}

float3 lerpLinearLight(float3 dst, float3 src, float a) {
    float3 d2 = dst * dst;
    float3 s2 = src * src;
    return sqrt(max(lerp(d2, s2, saturate(a)), float3(0.0, 0.0, 0.0)));
}

float3 sampleDetailBands(int maxIdx, float fc, float radius) {
    float3 acc = float3(0.0, 0.0, 0.0);
    float wSum = 0.0;
    if (radius <= 8.0) {
        int cMin = clamp(int(floor(fc - radius)), 0, maxIdx);
        int cMax = clamp(int(ceil(fc + radius)), 0, maxIdx);
        for (int c = cMin; c <= cMax; ++c) {
            float d = (float(c) - fc) / radius;
            if (abs(d) >= 1.0) continue;
            float wt = 0.5 + 0.5 * cos(3.14159265 * d);
            float3 cv = unpackCol(cols[c]);
            acc += wt * (cv * cv);
            wSum += wt;
        }
    } else {
        for (int k = 0; k < 15; ++k) {
            float d = ((float(k) + 0.5) / 15.0) * 2.0 - 1.0;
            float fk = fc + d * radius;
            int i0 = clamp(int(floor(fk)), 0, maxIdx);
            int i1 = clamp(i0 + 1, 0, maxIdx);
            float fr = saturate(fk - floor(fk));
            float3 cv = lerp(unpackCol(cols[i0]), unpackCol(cols[i1]), fr);
            float wt = 0.5 + 0.5 * cos(3.14159265 * d);
            acc += wt * (cv * cv);
            wSum += wt;
        }
    }
    return (wSum > 1e-5) ? sqrt(max(acc / wSum, float3(0.0, 0.0, 0.0))) : float3(0.0, 0.0, 0.0);
}

float4 waveformFragment(VSOut inp) : SV_Target {
    float w = max(viewportWidth, 1.0);
    float h = max(viewportHeight, 1.0);
    float s = max(backingScale, 1.0);
    // Exact pixel centers (px + 0.5, py + 0.5) avoid triangle-UV ULP drift at 1x DPI.
    float x = inp.position.x;
    float y = inp.position.y;

    float3 bg          = float3(0.032, 0.038, 0.050);
    float3 railBg      = float3(0.020, 0.024, 0.032);
    float3 colLow      = float3(0.0745098, 0.3058824, 0.8431373); // #134ED7
    float3 colMid      = float3(0.9969784, 0.6078431, 0.1686275); // #FE9B2B
    float3 colOverlap  = float3(0.6627451, 0.3607843, 0.1176471); // #A95C1E
    float3 colDownbeat = float3(1.00, 0.24, 0.20);
    float3 colAnchor   = float3(0.76, 0.48, 1.00);
    float3 colPlayhead = float3(1.00, 0.26, 0.22);

    float3 color = (isOverview == 0u && y < topRailPx) ? railBg : bg;

    if (isOverview == 0u) {
        float railLine = 1.0 - smoothstep(0.0, 1.0, abs(y - topRailPx));
        color = lerp(color, float3(0.14, 0.16, 0.20), railLine * 0.6);

        if (y >= topRailPx) {
            float waveH = max(h - topRailPx - 4.0 * s, 10.0);
            float midY = topRailPx + waveH * 0.5;
            float axis = 1.0 - smoothstep(0.0, 1.0, abs(y - midY));
            color = lerp(color, float3(0.18, 0.21, 0.27), axis * 0.45);
        }
    }

    // 1. Loop region tint (behind waveform)
    float span = max(tMax - tMin, 0.001);
    float pxPerSec = w / span;
    float curSec = (isOverview != 0u)
        ? (x / w) * max(durationSec, 0.001)
        : (tMin + (x / w) * span);

    if (isOverview == 0u && y >= topRailPx && cueCount > 0u) {
        for (uint ci = 0u; ci < cueCount; ++ci) {
            CueGPU c = cues[ci];
            if (c.endSec > c.startSec && curSec >= c.startSec && curSec <= c.endSec) {
                color = lerp(color, float3(1.0, 0.58, 0.12), 0.18);
            }
        }
    }

    // 2. 3-band RGB waveform (sub-pixel interpolated / 4x horizontal SSAA -> zero scrolling shimmer)
    if (totalCols > 0u && (isOverview != 0u || y >= topRailPx)) {
        int maxIdx = int(totalCols) - 1;

        if (isOverview != 0u) {
            float f0 = ((x - 0.5) / w) * float(totalCols);
            float f1 = ((x + 0.5) / w) * float(totalCols);
            float fSpan = f1 - f0;
            float low = 0.0;
            float mid = 0.0;
            float high = 0.0;
            if (fSpan < 1.0) {
                float fc = clamp((x / w) * float(maxIdx), 0.0, float(maxIdx));
                int i0 = clamp(int(floor(fc)), 0, maxIdx);
                int i1 = clamp(i0 + 1, 0, maxIdx);
                float fr = saturate(fc - floor(fc));
                float3 cv = lerp(unpackCol(cols[i0]), unpackCol(cols[i1]), fr);
                low = cv.x;
                mid = cv.y;
                high = cv.z;
            } else {
                int c0 = clamp(int(floor(f0)), 0, maxIdx);
                int c1 = clamp(max(c0, int(floor(f1))), 0, maxIdx);
                int stride = max(1, (c1 - c0 + 1) / 16);
                uint lMax = 0u, mMax = 0u, hMax = 0u;
                for (int c = c0; c <= c1; c += stride) {
                    uint p = cols[c];
                    lMax = max(lMax, p & 0xFFu);
                    mMax = max(mMax, (p >> 8) & 0xFFu);
                    hMax = max(hMax, (p >> 16) & 0xFFu);
                }
                low  = float(lMax) / 255.0;
                mid  = float(mMax) / 255.0;
                high = float(hMax) / 255.0;
            }

            float baseY = h - 2.0 * s;
            float maxH = max(h - 5.0 * s, 4.0);
            float normDist = (y <= baseY) ? ((baseY - y) / maxH) : 2.0;
            float aa = 1.15 / maxH;

            float peak = max(low, max(mid, high));
            float bandSum = max(low + mid + high, 1e-4);
            float hLow = peak * (low / bandSum);
            float hMid = peak * ((low + mid) / bandSum);

            float covHigh = (peak > 0.008) ? (1.0 - smoothstep(peak - aa, peak + aa, normDist)) : 0.0;
            float covMid  = (hMid > 0.008) ? (1.0 - smoothstep(hMid - aa, hMid + aa, normDist)) : 0.0;
            float covLow  = (hLow > 0.008) ? (1.0 - smoothstep(hLow - aa, hLow + aa, normDist)) : 0.0;

            float3 waveCol = color;
            waveCol = lerp(waveCol, float3(1.0, 1.0, 1.0), covHigh);
            waveCol = lerp(waveCol, colMid, covMid);
            waveCol = lerp(waveCol, colLow, covLow);

            float passed = (durationSec > 0.0 && curSec < playheadSec) ? 1.0 : 0.0;
            waveCol = lerp(waveCol, lerp(bg, waveCol, 0.48), passed * covHigh);
            color = waveCol;
        } else {
            float t0 = tMin + ((x - 0.5) / w) * span;
            float t1 = tMin + ((x + 0.5) / w) * span;
            float f0 = t0 * waveformFPS;
            float f1 = t1 * waveformFPS;
            if (t1 >= 0.0 && f0 < float(totalCols)) {
                float fSpan = max(f1 - f0, 0.0001);
                float radius = max(1.05, 1.40 * fSpan);
                float waveH = max(h - topRailPx - 4.0 * s, 10.0);
                float midY = topRailPx + waveH * 0.5;
                float halfH = max(waveH * 0.46, 4.0);
                float normDist = abs(y - midY) / halfH;
                float aa = 1.1 / halfH;

                int subCount = (fSpan > 0.75 || s < 1.5) ? 4 : 1;
                float3 accumColor = float3(0.0, 0.0, 0.0);
                for (int si = 0; si < subCount; ++si) {
                    float frac = (float(si) + 0.5) / float(subCount);
                    float fc = f0 + frac * fSpan;
                    float3 v = sampleDetailBands(maxIdx, fc, radius);
                    float covLow  = (v.x > 0.008) ? (1.0 - smoothstep(v.x - aa, v.x + aa, normDist)) : 0.0;
                    float covMid  = (v.y > 0.008) ? (1.0 - smoothstep(v.y - aa, v.y + aa, normDist)) : 0.0;
                    float covHigh = (v.z > 0.008) ? (1.0 - smoothstep(v.z - aa, v.z + aa, normDist)) : 0.0;

                    float3 waveCol = color;
                    waveCol = lerp(waveCol, colLow, covLow);
                    waveCol = lerp(waveCol, colMid, covMid);
                    waveCol = lerp(waveCol, colOverlap, min(covLow, covMid));
                    waveCol = lerp(waveCol, waveCol * 0.30 + float3(0.70, 0.70, 0.70), covHigh);
                    accumColor += min(waveCol, float3(1.0, 1.0, 1.0));
                }
                color = accumColor / float(subCount);
            }
        }
    }

    // 3. Detail-view beat grid ticks + red Bar-1 pills + GPU bar-number digits
    if (isOverview == 0u && beatCount > 0u) {
        float lookbackSec = (36.0 * s) / pxPerSec;
        float lookaheadSec = (4.0 * s) / pxPerSec;
        uint idx = lowerBoundBeat(beatCount, curSec - lookbackSec);
        for (uint bi = idx; bi < beatCount; ++bi) {
            BeatGPU b = beats[bi];
            if (b.timeSec > curSec + lookaheadSec) break;
            float bx = (b.timeSec - tMin) * pxPerSec;
            float dx = x - bx;
            bool isDownbeat = (b.beatNumber == 1u);

            if (y >= topRailPx) {
                if (isDownbeat) {
                    float lineCov = verticalLineCoverage(dx, 1.4 * s);
                    if (lineCov > 0.0) {
                        color = lerpLinearLight(color, colDownbeat, lineCov);
                    }
                } else {
                    float lineCov = verticalLineCoverage(dx, 1.0 * s);
                    if (lineCov > 0.0) {
                        color = lerpLinearLight(color, float3(1.0, 1.0, 1.0), lineCov * 0.42);
                    }
                }
            } else if (isDownbeat) {
                uint nDigits = countDigits(b.barNumber);
                float cellPx = max(1.0, round(1.1 * s));
                float textW = (float(nDigits) * 5.0 - 1.0) * cellPx;
                float textH = 5.0 * cellPx;
                float padX = 3.5 * s;
                float pillW = max(14.0 * s, textW + 2.0 * padX);
                float pillH = max(textH + 3.0 * s, topRailPx - 3.0 * s);
                float pillX = bx - 0.5 * s;
                float pillY = (topRailPx - pillH) * 0.5;

                float lx = x - pillX;
                float ly = y - pillY;
                if (lx >= -1.0 && lx <= pillW + 1.0 && ly >= -1.0 && ly <= pillH + 1.0) {
                    float r = 2.5 * s;
                    float2 halfSize = float2(pillW, pillH) * 0.5;
                    float2 q = abs(float2(lx, ly) - halfSize) - (halfSize - float2(r, r));
                    float sdf = length(max(q, float2(0.0, 0.0))) + min(max(q.x, q.y), 0.0) - r;
                    float pillCov = saturate(0.5 - sdf);
                    if (pillCov > 0.0) {
                        color = lerpLinearLight(color, colDownbeat, pillCov);
                        // Keep Y snapped to integer pixels (static vertical position,
                        // zero ULP row drops at 1x), while X stays continuous in lockstep
                        // with the pill using 1px horizontal box-filter AA in linear light.
                        float textX = pillX + (pillW - textW) * 0.5;
                        float textY = round(pillY + (pillH - textH) * 0.5);
                        float tx = x - textX;
                        float ty = y - textY;
                        float digitCov = sampleBarNumber(b.barNumber, tx, ty, cellPx, nDigits);
                        if (digitCov > 0.0) {
                            color = lerpLinearLight(color, float3(1.0, 1.0, 1.0), digitCov * pillCov);
                        }
                    }
                }
            }
        }
    }

    // 4. PhaseIt / manual split anchors
    if (anchorCount > 0u) {
        for (uint ai = 0u; ai < anchorCount; ++ai) {
            float aSec = anchors[ai];
            if (isOverview != 0u) {
                if (durationSec > 0.0) {
                    float ax = (aSec / durationSec) * w;
                    if (y <= 6.0 * s) {
                        float cov = 1.0 - smoothstep(0.5 * s, 1.1 * s, abs(x - ax));
                        color = lerp(color, colAnchor, cov);
                    }
                }
            } else {
                float ax = (aSec - tMin) * pxPerSec;
                if (abs(x - ax) <= 6.0 * s) {
                    if (y < topRailPx) {
                        float cy = topRailPx * 0.5;
                        float manh = abs(x - ax) + abs(y - cy);
                        float cov = 1.0 - smoothstep(3.8 * s, 4.8 * s, manh);
                        color = lerp(color, colAnchor, cov);
                    } else {
                        float cov = verticalLineCoverage(x - ax, 1.0 * s);
                        if (cov > 0.0) {
                            color = lerpLinearLight(color, colAnchor, cov * 0.65);
                        }
                    }
                }
            }
        }
    }

    // 5. Cue triangles (detail) & cue ticks (overview) — Rekordbox Colorful A–H palette
    if (cueCount > 0u) {
        for (uint ci = 0u; ci < cueCount; ++ci) {
            CueGPU c = cues[ci];
            float3 cCol;
            if (c.endSec > c.startSec) {
                cCol = float3(1.0, 0.58, 0.12);
            } else if (c.kind >= 1u && c.kind <= 8u) {
                cCol = HOT_CUE_COLORS[c.kind - 1u];
            } else {
                cCol = float3(1.0, 0.24, 0.20);
            }
            if (isOverview != 0u) {
                if (durationSec > 0.0) {
                    float cx = (c.startSec / durationSec) * w;
                    float cov = 1.0 - smoothstep(0.5 * s, 1.1 * s, abs(x - cx));
                    color = lerp(color, cCol, cov * 0.9);
                }
            } else {
                float cx = (c.startSec - tMin) * pxPerSec;
                if (y >= topRailPx && abs(x - cx) <= 1.2 * s) {
                    float tickCov = verticalLineCoverage(x - cx, 1.0 * s);
                    if (tickCov > 0.0) {
                        color = lerpLinearLight(color, cCol, tickCov * 0.55);
                    }
                }
                float triH = 7.0 * s;
                if (y >= h - triH && abs(x - cx) <= 5.0 * s) {
                    float dy = y - (h - triH);
                    float halfW = (dy / triH) * 4.5 * s;
                    float cov = 1.0 - smoothstep(halfW - 0.5, halfW + 0.6, abs(x - cx));
                    color = lerp(color, cCol, cov);
                }
            }
        }
    }

    // 5b. Pioneer CDJ / Rekordbox temporary CUE triangle (orange, bottom edge)
    if (durationSec > 0.0 && tempCueSec >= 0.0) {
        float3 cdjCueCol = float3(1.0, 0.54, 0.06);
        if (isOverview != 0u) {
            float cx = saturate(tempCueSec / durationSec) * w;
            float triH = 6.0 * s;
            if (y >= h - triH && abs(x - cx) <= 5.0 * s) {
                float dy = y - (h - triH);
                float halfW = (dy / triH) * 4.5 * s;
                float cov = 1.0 - smoothstep(halfW - 0.5, halfW + 0.6, abs(x - cx));
                color = lerp(color, cdjCueCol, cov);
            }
        } else {
            float cx = (tempCueSec - tMin) * pxPerSec;
            float triH = 8.5 * s;
            if (y >= h - triH - 1.0 * s && abs(x - cx) <= 7.5 * s) {
                float dy = max(0.0, y - (h - triH));
                float halfW = (dy / triH) * 6.0 * s;
                float outlineCov = 1.0 - smoothstep(halfW + 0.4 * s, halfW + 1.4 * s, abs(x - cx));
                float fillCov = (y >= h - triH)
                    ? (1.0 - smoothstep(halfW - 0.5, halfW + 0.6, abs(x - cx)))
                    : 0.0;
                color = lerp(color, float3(0.04, 0.04, 0.05), outlineCov * 0.75);
                color = lerp(color, cdjCueCol, fillCov);
            }
        }
    }

    // 6. Overview viewport highlight box & playhead OR Detail centered red playhead
    if (isOverview != 0u) {
        if (durationSec > 0.0) {
            float halfWin = visibleDurationSec * 0.5;
            float v0 = saturate((playheadSec - halfWin) / durationSec) * w;
            float v1 = saturate((playheadSec + halfWin) / durationSec) * w;
            if (v1 - v0 < 4.0 * s) {
                float midX = (v0 + v1) * 0.5;
                v0 = midX - 2.0 * s;
                v1 = midX + 2.0 * s;
            }
            if (x >= v0 && x <= v1) {
                color = lerp(color, float3(1.0, 1.0, 1.0), 0.14);
            }
            float border = max(
                (y >= 0.0 && y <= h && (abs(x - v0) <= 0.85 * s || abs(x - v1) <= 0.85 * s)) ? 1.0 : 0.0,
                (x >= v0 && x <= v1 && (y <= 1.0 * s || y >= h - 1.0 * s)) ? 1.0 : 0.0
            );
            color = lerp(color, float3(1.0, 1.0, 1.0), border * 0.55);

            float px = saturate(playheadSec / durationSec) * w;
            float pCov = 1.0 - smoothstep(0.65 * s, 1.25 * s, abs(x - px));
            color = lerp(color, colPlayhead, pCov);
        }
    } else {
        float centerX = w * 0.5;
        float pCov = 1.0 - smoothstep(0.75 * s, 1.35 * s, abs(x - centerX));
        color = lerp(color, colPlayhead, pCov);

        float headH = 6.0 * s;
        if (y <= headH) {
            float halfW = ((headH - y) / headH) * 5.0 * s;
            float tCov = 1.0 - smoothstep(halfW - 0.5, halfW + 0.6, abs(x - centerX));
            color = lerp(color, colPlayhead, tCov);
        }
    }

    return float4(color, 1.0);
}
