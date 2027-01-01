import AppKit
import Metal
import QuartzCore
import SwiftUI
import os

/// GPU-side beat marker entry (16 bytes, aligned).
private struct BeatGPU {
    var timeSec: Float
    var beatNumber: UInt32
    var barNumber: UInt32
    var _pad: UInt32 = 0
}

/// GPU-side cue / loop marker entry (16 bytes, aligned).
private struct CueGPU {
    var startSec: Float
    /// Negative when plain cue (no loop).
    var endSec: Float
    /// 0 = memory cue (red), >0 = hot cue (green).
    var kind: UInt32
    var _pad: UInt32 = 0
}

/// Uniform block shared with the unified Metal deck shader.
private struct WaveformUniforms {
    var viewportWidth: Float
    var viewportHeight: Float
    var topRailPx: Float
    var backingScale: Float
    var tMin: Float
    var tMax: Float
    var playheadSec: Float
    var durationSec: Float
    var visibleDurationSec: Float
    var waveformFPS: Float
    var totalCols: UInt32
    var beatCount: UInt32
    var anchorCount: UInt32
    var cueCount: UInt32
    var isOverview: UInt32
    var tempCueSec: Float
}

/// Shared Metal device + unified Rekordbox 3-band waveform & beat-grid shader.
/// Everything (waveform, cues/loops, beat ticks, red Bar-1 lines + GPU bar-number
/// badges, anchors, viewport box, and playhead needle) renders in ONE single
/// GPU pass on ONE `CAMetalLayer`, completely eliminating layer desync and jitter.
private final class WaveformMetalPipeline: @unchecked Sendable {
    static let shared = WaveformMetalPipeline()

    let device: MTLDevice?
    let commandQueue: MTLCommandQueue?
    let pipelineState: MTLRenderPipelineState?

    private static let shaderSource = """
        #include <metal_stdlib>
        using namespace metal;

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

        struct Uniforms {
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

        struct VertexOut {
            float4 position [[position]];
            float2 uv;
        };

        // Crisp 4x5 pixel font bitmasks (LSB = top-left, 4 cols x 5 rows = 20 bits) for digits 0..9.
        constant uint DIGIT_FONT[10] = {
            // 0: 0110 / 1001 / 1001 / 1001 / 0110
            (0x6u) | (0x9u << 4) | (0x9u << 8) | (0x9u << 12) | (0x6u << 16),
            // 1: 0100 / 1100 / 0100 / 0100 / 1110
            (0x2u) | (0x3u << 4) | (0x2u << 8) | (0x2u << 12) | (0x7u << 16),
            // 2: 0110 / 1001 / 0010 / 0100 / 1111
            (0x6u) | (0x9u << 4) | (0x4u << 8) | (0x2u << 12) | (0xFu << 16),
            // 3: 1110 / 0001 / 0110 / 0001 / 1110
            (0x7u) | (0x8u << 4) | (0x6u << 8) | (0x8u << 12) | (0x7u << 16),
            // 4: 1001 / 1001 / 1111 / 0001 / 0001
            (0x9u) | (0x9u << 4) | (0xFu << 8) | (0x8u << 12) | (0x8u << 16),
            // 5: 1111 / 1000 / 1110 / 0001 / 1110
            (0xFu) | (0x1u << 4) | (0x7u << 8) | (0x8u << 12) | (0x7u << 16),
            // 6: 0110 / 1000 / 1110 / 1001 / 0110
            (0x6u) | (0x1u << 4) | (0x7u << 8) | (0x9u << 12) | (0x6u << 16),
            // 7: 1111 / 0001 / 0010 / 0100 / 0100
            (0xFu) | (0x8u << 4) | (0x4u << 8) | (0x2u << 12) | (0x2u << 16),
            // 8: 0110 / 1001 / 0110 / 1001 / 0110
            (0x6u) | (0x9u << 4) | (0x6u << 8) | (0x9u << 12) | (0x6u << 16),
            // 9: 0110 / 1001 / 0111 / 0001 / 0110
            (0x6u) | (0x9u << 4) | (0xEu << 8) | (0x8u << 12) | (0x6u << 16)
        };

        // Exact Rekordbox 7 "Colorful" palette for Hot Cues A..H (slots 1..8).
        constant float3 HOT_CUE_COLORS[8] = {
            float3(235.0/255.0,  75.0/255.0, 113.0/255.0), // A #EB4B71
            float3( 98.0/255.0, 170.0/255.0, 215.0/255.0), // B #62AAD7
            float3(140.0/255.0, 191.0/255.0,  82.0/255.0), // C #8CBF52
            float3(162.0/255.0, 116.0/255.0, 247.0/255.0), // D #A274F7
            float3(104.0/255.0, 207.0/255.0, 120.0/255.0), // E #68CF78
            float3(209.0/255.0, 107.0/255.0,  50.0/255.0), // F #D16B32
            float3( 58.0/255.0,  89.0/255.0, 246.0/255.0), // G #3A59F6
            float3(192.0/255.0, 176.0/255.0,  57.0/255.0)  // H #C0B039
        };

        inline float sampleDigit(uint digit, int gx, int gy) {
            if (digit > 9 || gx < 0 || gx >= 4 || gy < 0 || gy >= 5) return 0.0;
            uint bit = uint(gy * 4 + gx);
            return ((DIGIT_FONT[digit] >> bit) & 1u) != 0u ? 1.0 : 0.0;
        }

        inline float sampleBarNumberPoint(uint barNum, float localX, float localY, float cellPx, uint nDigits) {
            int gy = int(floor(localY / cellPx));
            if (gy < 0 || gy >= 5) return 0.0;
            float glyphAdvance = 5.0 * cellPx; // 4px glyph + 1px spacing
            int slot = int(floor(localX / glyphAdvance));
            if (slot < 0 || uint(slot) >= nDigits) return 0.0;
            int gx = int(floor((localX - float(slot) * glyphAdvance) / cellPx));
            if (gx < 0 || gx >= 4) return 0.0;

            // Extract `slot`-th most-significant decimal digit
            uint div = 1u;
            for (uint k = uint(slot) + 1u; k < nDigits; ++k) {
                div *= 10u;
            }
            uint digit = (barNum / div) % 10u;
            return sampleDigit(digit, gx, gy);
        }

        // Exact 1-pixel horizontal box-filtered glyph sampling: eliminates both
        // horizontal snapping judder and 1x sub-pixel stroke dropping/doubling.
        inline float sampleBarNumber(uint barNum, float localX, float localY, float cellPx, uint nDigits) {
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

        inline uint countDigits(uint n) {
            if (n >= 1000u) return 4u;
            if (n >= 100u) return 3u;
            if (n >= 10u) return 2u;
            return 1u;
        }

        // Binary search: first beat index with beats[idx].timeSec >= target
        inline uint lowerBoundBeat(device const BeatGPU *beats, uint count, float target) {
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

        vertex VertexOut waveformVertex(uint vid [[vertex_id]]) {
            float2 pos[3] = {
                float2(-1.0, -1.0),
                float2( 3.0, -1.0),
                float2(-1.0,  3.0)
            };
            VertexOut out;
            out.position = float4(pos[vid], 0.0, 1.0);
            out.uv = float2((pos[vid].x + 1.0) * 0.5, (1.0 - pos[vid].y) * 0.5);
            return out;
        }

        // Exact 1-pixel box-filter overlap for a vertical line of width `widthPx`
        // centered at `dx = 0`. Conserves total area identically at every sub-pixel x.
        inline float verticalLineCoverage(float dx, float widthPx) {
            float halfW = 0.5 * widthPx;
            return max(0.0, min(halfW, dx + 0.5) - max(-halfW, dx - 0.5));
        }

        // Approximate linear-light blend (gamma 2.0) so sub-pixel 1px lines keep
        // constant physical luminance as they scroll across 1x pixel boundaries.
        inline float3 mixLinearLight(float3 dst, float3 src, float a) {
            float3 d2 = dst * dst;
            float3 s2 = src * src;
            return sqrt(max(mix(d2, s2, clamp(a, 0.0, 1.0)), float3(0.0)));
        }

        // C1-continuous Hann-windowed L2 band-limited sample at continuous column `fc`.
        inline float3 sampleDetailBands(
            device const uchar4 *cols,
            int maxIdx,
            float fc,
            float radius
        ) {
            float3 acc = float3(0.0);
            float wSum = 0.0;
            if (radius <= 8.0) {
                int cMin = clamp(int(floor(fc - radius)), 0, maxIdx);
                int cMax = clamp(int(ceil(fc + radius)), 0, maxIdx);
                for (int c = cMin; c <= cMax; ++c) {
                    float d = (float(c) - fc) / radius;
                    if (abs(d) >= 1.0) continue;
                    float wt = 0.5 + 0.5 * cos(3.14159265 * d);
                    float3 cv = float3(cols[c].xyz) / 255.0;
                    acc += wt * (cv * cv);
                    wSum += wt;
                }
            } else {
                for (int k = 0; k < 15; ++k) {
                    float d = ((float(k) + 0.5) / 15.0) * 2.0 - 1.0;
                    float fk = fc + d * radius;
                    int i0 = clamp(int(floor(fk)), 0, maxIdx);
                    int i1 = clamp(i0 + 1, 0, maxIdx);
                    float fr = clamp(fk - floor(fk), 0.0, 1.0);
                    float3 cv = mix(float3(cols[i0].xyz), float3(cols[i1].xyz), fr) / 255.0;
                    float wt = 0.5 + 0.5 * cos(3.14159265 * d);
                    acc += wt * (cv * cv);
                    wSum += wt;
                }
            }
            return (wSum > 1e-5) ? sqrt(max(acc / wSum, float3(0.0))) : float3(0.0);
        }

        fragment float4 waveformFragment(
            VertexOut in [[stage_in]],
            constant Uniforms &u [[buffer(0)]],
            device const uchar4 *cols [[buffer(1)]],
            device const BeatGPU *beats [[buffer(2)]],
            device const float *anchors [[buffer(3)]],
            device const CueGPU *cues [[buffer(4)]]
        ) {
            float w = max(u.viewportWidth, 1.0);
            float h = max(u.viewportHeight, 1.0);
            float s = max(u.backingScale, 1.0);
            // Use exact pixel-center fragment coordinates (px + 0.5, py + 0.5) to
            // avoid fullscreen-triangle UV float32 ULP drift on 1x displays.
            float x = in.position.x;
            float y = in.position.y;

            float3 bg = float3(0.032, 0.038, 0.050);
            float3 railBg = float3(0.020, 0.024, 0.032);
            // Rekordbox 3-band palette & overlap blend adapted from FizzyApple12/dj-tools
            // (Copyright (c) 2026 FizzyApple12, MIT License; see THIRD_PARTY_NOTICES.md).
            float3 colLow     = float3(0.0745098, 0.3058824, 0.8431373); // #134ED7
            float3 colMid     = float3(0.9969784, 0.6078431, 0.1686275); // #FE9B2B
            float3 colOverlap = float3(0.6627451, 0.3607843, 0.1176471); // #A95C1E
            float3 colDownbeat = float3(1.00, 0.24, 0.20);
            float3 colAnchor   = float3(0.76, 0.48, 1.00);
            float3 colPlayhead = float3(1.00, 0.26, 0.22);

            float3 color = (u.isOverview == 0 && y < u.topRailPx) ? railBg : bg;

            // Subtle rail separator + center axis on detail view
            if (u.isOverview == 0) {
                float railLine = 1.0 - smoothstep(0.0, 1.0, abs(y - u.topRailPx));
                color = mix(color, float3(0.14, 0.16, 0.20), railLine * 0.6);

                if (y >= u.topRailPx) {
                    float waveH = max(h - u.topRailPx - 4.0 * s, 10.0);
                    float midY = u.topRailPx + waveH * 0.5;
                    float axis = 1.0 - smoothstep(0.0, 1.0, abs(y - midY));
                    color = mix(color, float3(0.18, 0.21, 0.27), axis * 0.45);
                }
            }

            // 1. Loop region tint (behind waveform)
            float span = max(u.tMax - u.tMin, 0.001);
            float pxPerSec = w / span;
            float curSec = (u.isOverview != 0)
                ? (x / w) * max(u.durationSec, 0.001)
                : (u.tMin + (x / w) * span);

            if (u.isOverview == 0 && y >= u.topRailPx && u.cueCount > 0u) {
                for (uint ci = 0u; ci < u.cueCount; ++ci) {
                    CueGPU c = cues[ci];
                    if (c.endSec > c.startSec && curSec >= c.startSec && curSec <= c.endSec) {
                        color = mix(color, float3(1.0, 0.58, 0.12), 0.18);
                    }
                }
            }

            // 2. 3-band RGB waveform (sub-pixel interpolated / 4x horizontal SSAA -> zero scrolling shimmer)
            if (u.totalCols > 0u && (u.isOverview != 0 || y >= u.topRailPx)) {
                int maxIdx = int(u.totalCols) - 1;

                if (u.isOverview != 0) {
                    float f0 = ((x - 0.5) / w) * float(u.totalCols);
                    float f1 = ((x + 0.5) / w) * float(u.totalCols);
                    float fSpan = f1 - f0;
                    float low = 0.0;
                    float mid = 0.0;
                    float high = 0.0;
                    if (fSpan < 1.0) {
                        // Smooth linear interpolation when upsampling on ultrawide / short tracks
                        float fc = clamp((x / w) * float(maxIdx), 0.0, float(maxIdx));
                        int i0 = clamp(int(floor(fc)), 0, maxIdx);
                        int i1 = clamp(i0 + 1, 0, maxIdx);
                        float fr = clamp(fc - floor(fc), 0.0, 1.0);
                        float3 cv = mix(float3(cols[i0].xyz), float3(cols[i1].xyz), fr) / 255.0;
                        low = cv.x;
                        mid = cv.y;
                        high = cv.z;
                    } else {
                        int c0 = clamp(int(floor(f0)), 0, maxIdx);
                        int c1 = clamp(max(c0, int(floor(f1))), 0, maxIdx);
                        int stride = max(1, (c1 - c0 + 1) / 16);
                        uint lMax = 0, mMax = 0, hMax = 0;
                        for (int c = c0; c <= c1; c += stride) {
                            uchar4 v = cols[c];
                            lMax = max(lMax, uint(v.x));
                            mMax = max(mMax, uint(v.y));
                            hMax = max(hMax, uint(v.z));
                        }
                        low  = float(lMax) / 255.0;
                        mid  = float(mMax) / 255.0;
                        high = float(hMax) / 255.0;
                    }

                    // Stacked 3-band overview (Low bottom -> Mid middle -> High cap)
                    // with 0.5x dimming for the played region left of the playhead.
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
                    waveCol = mix(waveCol, float3(1.0), covHigh);
                    waveCol = mix(waveCol, colMid, covMid);
                    waveCol = mix(waveCol, colLow, covLow);

                    float passed = (u.durationSec > 0.0 && curSec < u.playheadSec) ? 1.0 : 0.0;
                    waveCol = mix(waveCol, mix(bg, waveCol, 0.48), passed * covHigh);
                    color = waveCol;
                } else {
                    float t0 = u.tMin + ((x - 0.5) / w) * span;
                    float t1 = u.tMin + ((x + 0.5) / w) * span;
                    float f0 = t0 * u.waveformFPS;
                    float f1 = t1 * u.waveformFPS;
                    if (t1 >= 0.0 && f0 < float(u.totalCols)) {
                        float fSpan = max(f1 - f0, 0.0001);
                        float radius = max(1.05, 1.40 * fSpan);
                        float waveH = max(h - u.topRailPx - 4.0 * s, 10.0);
                        float midY = u.topRailPx + waveH * 0.5;
                        float halfH = max(waveH * 0.46, 4.0);
                        float normDist = abs(y - midY) / halfH;
                        float aa = 1.1 / halfH;

                        // 4x horizontal sub-pixel coverage supersampling when downsampling
                        // (e.g. 1x displays or zoomed-out views) conserves transient area
                        // across pixel boundaries (<1% shimmer vs ~12% single-sampled).
                        int subCount = (fSpan > 0.75 || s < 1.5) ? 4 : 1;
                        float3 accumColor = float3(0.0);
                        for (int si = 0; si < subCount; ++si) {
                            float frac = (float(si) + 0.5) / float(subCount);
                            float fc = f0 + frac * fSpan;
                            float3 v = sampleDetailBands(cols, maxIdx, fc, radius);
                            float covLow  = (v.x > 0.008) ? (1.0 - smoothstep(v.x - aa, v.x + aa, normDist)) : 0.0;
                            float covMid  = (v.y > 0.008) ? (1.0 - smoothstep(v.y - aa, v.y + aa, normDist)) : 0.0;
                            float covHigh = (v.z > 0.008) ? (1.0 - smoothstep(v.z - aa, v.z + aa, normDist)) : 0.0;

                            float3 waveCol = color;
                            waveCol = mix(waveCol, colLow, covLow);
                            waveCol = mix(waveCol, colMid, covMid);
                            waveCol = mix(waveCol, colOverlap, min(covLow, covMid));
                            waveCol = mix(waveCol, waveCol * 0.30 + float3(0.70), covHigh);
                            accumColor += min(waveCol, float3(1.0));
                        }
                        color = accumColor / float(subCount);
                    }
                }
            }

            // 3. Detail-view beat grid ticks + red Bar-1 pills + bar numbers (baked into same pass!)
            if (u.isOverview == 0 && u.beatCount > 0u) {
                // Look back up to 36pt worth of time so bar-number pills extending to the right of a Bar-1 line are covered
                float lookbackSec = (36.0 * s) / pxPerSec;
                float lookaheadSec = (4.0 * s) / pxPerSec;
                uint idx = lowerBoundBeat(beats, u.beatCount, curSec - lookbackSec);
                for (uint bi = idx; bi < u.beatCount; ++bi) {
                    BeatGPU b = beats[bi];
                    if (b.timeSec > curSec + lookaheadSec) break;
                    float bx = (b.timeSec - u.tMin) * pxPerSec;
                    float dx = x - bx;
                    bool isDownbeat = (b.beatNumber == 1u);

                    if (y >= u.topRailPx) {
                        if (isDownbeat) {
                            float lineCov = verticalLineCoverage(dx, 1.4 * s);
                            if (lineCov > 0.0) {
                                color = mixLinearLight(color, colDownbeat, lineCov);
                            }
                        } else {
                            float lineCov = verticalLineCoverage(dx, 1.0 * s);
                            if (lineCov > 0.0) {
                                color = mixLinearLight(color, float3(1.0), lineCov * 0.42);
                            }
                        }
                    } else if (isDownbeat) {
                        // Red rounded pill + crisp GPU bar-number digits right on the top rail
                        uint nDigits = countDigits(b.barNumber);
                        float cellPx = max(1.0, round(1.1 * s));
                        float textW = (float(nDigits) * 5.0 - 1.0) * cellPx;
                        float textH = 5.0 * cellPx;
                        float padX = 3.5 * s;
                        float pillW = max(14.0 * s, textW + 2.0 * padX);
                        float pillH = max(textH + 3.0 * s, u.topRailPx - 3.0 * s);
                        float pillX = bx - 0.5 * s;
                        float pillY = (u.topRailPx - pillH) * 0.5;

                        float lx = x - pillX;
                        float ly = y - pillY;
                        if (lx >= -1.0 && lx <= pillW + 1.0 && ly >= -1.0 && ly <= pillH + 1.0) {
                            // Rounded rect SDF with exact linear AA in linear light
                            float r = 2.5 * s;
                            float2 halfSize = float2(pillW, pillH) * 0.5;
                            float2 q = abs(float2(lx, ly) - halfSize) - (halfSize - float2(r));
                            float sdf = length(max(q, 0.0)) + min(max(q.x, q.y), 0.0) - r;
                            float pillCov = clamp(0.5 - sdf, 0.0, 1.0);
                            if (pillCov > 0.0) {
                                color = mixLinearLight(color, colDownbeat, pillCov);
                                // Keep Y snapped to integer pixels (static vertical position,
                                // zero ULP row drops at 1x), while X stays continuous in lockstep
                                // with the pill using 1px horizontal box-filter AA in linear light.
                                float textX = pillX + (pillW - textW) * 0.5;
                                float textY = round(pillY + (pillH - textH) * 0.5);
                                float tx = x - textX;
                                float ty = y - textY;
                                float digitCov = sampleBarNumber(b.barNumber, tx, ty, cellPx, nDigits);
                                if (digitCov > 0.0) {
                                    color = mixLinearLight(color, float3(1.0), digitCov * pillCov);
                                }
                            }
                        }
                    }
                }
            }

            // 4. PhaseIt / manual split anchors
            if (u.anchorCount > 0u) {
                for (uint ai = 0u; ai < u.anchorCount; ++ai) {
                    float aSec = anchors[ai];
                    if (u.isOverview != 0) {
                        if (u.durationSec > 0.0) {
                            float ax = (aSec / u.durationSec) * w;
                            if (y <= 6.0 * s) {
                                float cov = 1.0 - smoothstep(0.5 * s, 1.1 * s, abs(x - ax));
                                color = mix(color, colAnchor, cov);
                            }
                        }
                    } else {
                        float ax = (aSec - u.tMin) * pxPerSec;
                        if (abs(x - ax) <= 6.0 * s) {
                            if (y < u.topRailPx) {
                                float cy = u.topRailPx * 0.5;
                                float manh = abs(x - ax) + abs(y - cy);
                                float cov = 1.0 - smoothstep(3.8 * s, 4.8 * s, manh);
                                color = mix(color, colAnchor, cov);
                            } else {
                                float cov = verticalLineCoverage(x - ax, 1.0 * s);
                                if (cov > 0.0) {
                                    color = mixLinearLight(color, colAnchor, cov * 0.65);
                                }
                            }
                        }
                    }
                }
            }

            // 5. Cue triangles (detail) & cue ticks (overview) — exact Rekordbox Colorful A–H palette
            if (u.cueCount > 0u) {
                for (uint ci = 0u; ci < u.cueCount; ++ci) {
                    CueGPU c = cues[ci];
                    float3 cCol;
                    if (c.endSec > c.startSec) {
                        cCol = float3(1.0, 0.58, 0.12);
                    } else if (c.kind >= 1u && c.kind <= 8u) {
                        cCol = HOT_CUE_COLORS[c.kind - 1u];
                    } else {
                        cCol = float3(1.0, 0.24, 0.20);
                    }
                    if (u.isOverview != 0) {
                        if (u.durationSec > 0.0) {
                            float cx = (c.startSec / u.durationSec) * w;
                            float cov = 1.0 - smoothstep(0.5 * s, 1.1 * s, abs(x - cx));
                            color = mix(color, cCol, cov * 0.9);
                        }
                    } else {
                        float cx = (c.startSec - u.tMin) * pxPerSec;
                        if (y >= u.topRailPx && abs(x - cx) <= 1.2 * s) {
                            float tickCov = verticalLineCoverage(x - cx, 1.0 * s);
                            if (tickCov > 0.0) {
                                color = mixLinearLight(color, cCol, tickCov * 0.55);
                            }
                        }
                        float triH = 7.0 * s;
                        if (y >= h - triH && abs(x - cx) <= 5.0 * s) {
                            float dy = y - (h - triH);
                            float halfW = (dy / triH) * 4.5 * s;
                            float cov = 1.0 - smoothstep(halfW - 0.5, halfW + 0.6, abs(x - cx));
                            color = mix(color, cCol, cov);
                        }
                    }
                }
            }

            // 5b. Pioneer CDJ / Rekordbox temporary CUE triangle (orange, bottom edge)
            if (u.durationSec > 0.0 && u.tempCueSec >= 0.0) {
                float3 cdjCueCol = float3(1.0, 0.54, 0.06);
                if (u.isOverview != 0) {
                    float cx = clamp(u.tempCueSec / u.durationSec, 0.0, 1.0) * w;
                    float triH = 6.0 * s;
                    if (y >= h - triH && abs(x - cx) <= 5.0 * s) {
                        float dy = y - (h - triH);
                        float halfW = (dy / triH) * 4.5 * s;
                        float cov = 1.0 - smoothstep(halfW - 0.5, halfW + 0.6, abs(x - cx));
                        color = mix(color, cdjCueCol, cov);
                    }
                } else {
                    float cx = (u.tempCueSec - u.tMin) * pxPerSec;
                    float triH = 8.5 * s;
                    if (y >= h - triH - 1.0 * s && abs(x - cx) <= 7.5 * s) {
                        float dy = max(0.0, y - (h - triH));
                        float halfW = (dy / triH) * 6.0 * s;
                        float outlineCov = 1.0 - smoothstep(halfW + 0.4 * s, halfW + 1.4 * s, abs(x - cx));
                        float fillCov = (y >= h - triH)
                            ? (1.0 - smoothstep(halfW - 0.5, halfW + 0.6, abs(x - cx)))
                            : 0.0;
                        color = mix(color, float3(0.04, 0.04, 0.05), outlineCov * 0.75);
                        color = mix(color, cdjCueCol, fillCov);
                    }
                }
            }

            // 6. Overview viewport highlight box & playhead OR Detail centered red playhead
            if (u.isOverview != 0) {
                if (u.durationSec > 0.0) {
                    float halfWin = u.visibleDurationSec * 0.5;
                    float v0 = clamp((u.playheadSec - halfWin) / u.durationSec, 0.0, 1.0) * w;
                    float v1 = clamp((u.playheadSec + halfWin) / u.durationSec, 0.0, 1.0) * w;
                    if (v1 - v0 < 4.0 * s) {
                        float mid = (v0 + v1) * 0.5;
                        v0 = mid - 2.0 * s;
                        v1 = mid + 2.0 * s;
                    }
                    if (x >= v0 && x <= v1) {
                        color = mix(color, float3(1.0), 0.14);
                    }
                    float border = max(
                        (y >= 0.0 && y <= h && (abs(x - v0) <= 0.85 * s || abs(x - v1) <= 0.85 * s)) ? 1.0 : 0.0,
                        (x >= v0 && x <= v1 && (y <= 1.0 * s || y >= h - 1.0 * s)) ? 1.0 : 0.0
                    );
                    color = mix(color, float3(1.0), border * 0.55);

                    float px = clamp(u.playheadSec / u.durationSec, 0.0, 1.0) * w;
                    float pCov = 1.0 - smoothstep(0.65 * s, 1.25 * s, abs(x - px));
                    color = mix(color, colPlayhead, pCov);
                }
            } else {
                float centerX = w * 0.5;
                float pCov = 1.0 - smoothstep(0.75 * s, 1.35 * s, abs(x - centerX));
                color = mix(color, colPlayhead, pCov);

                // Top playhead pointer triangle
                float headH = 6.0 * s;
                if (y <= headH) {
                    float halfW = ((headH - y) / headH) * 5.0 * s;
                    float tCov = 1.0 - smoothstep(halfW - 0.5, halfW + 0.6, abs(x - centerX));
                    color = mix(color, colPlayhead, tCov);
                }
            }

            return float4(color, 1.0);
        }
        """

    private init() {
        guard let dev = MTLCreateSystemDefaultDevice(),
            let queue = dev.makeCommandQueue()
        else {
            device = nil
            commandQueue = nil
            pipelineState = nil
            return
        }
        device = dev
        commandQueue = queue

        do {
            let lib = try dev.makeLibrary(source: Self.shaderSource, options: nil)
            let desc = MTLRenderPipelineDescriptor()
            desc.vertexFunction = lib.makeFunction(name: "waveformVertex")
            desc.fragmentFunction = lib.makeFunction(name: "waveformFragment")
            desc.colorAttachments[0].pixelFormat = .bgra8Unorm
            pipelineState = try dev.makeRenderPipelineState(descriptor: desc)
        } catch {
            fputs("WaveformMetalPipeline shader compile error: \(error)\n", stderr)
            pipelineState = nil
        }
    }
}

/// Unified GPU-rendered Rekordbox waveform + beat-grid + cue + playhead view.
/// Driven directly by `NSView.displayLink` (`CADisplayLink`) synced to
/// `AudioDeckController.interpolatedPlayheadSec(at:)` — zero SwiftUI redraws
/// per frame, zero layer desync, silky 60/120Hz ProMotion scrolling.
struct MetalWaveformView: NSViewRepresentable {
    let audioDeck: AudioDeckController
    let rgbData: [UInt8]
    let waveformFPS: Double
    let durationSec: Double
    let pointsPerSec: Double
    let beats: [DecodedBeat]
    let anchorsSec: [Double]
    let cues: [CueMark]
    let topRailPt: CGFloat
    let isOverview: Bool
    let isPlaying: Bool
    let onScrub: (Double) -> Void
    let onZoom: ((Double) -> Void)?

    func makeNSView(context: Context) -> MetalWaveformNSView {
        MetalWaveformNSView()
    }

    func sizeThatFits(_ proposal: ProposedViewSize, nsView: MetalWaveformNSView, context: Context) -> CGSize? {
        CGSize(
            width: proposal.width ?? 200,
            height: proposal.height ?? (isOverview ? 28 : 86)
        )
    }

    func updateNSView(_ view: MetalWaveformNSView, context: Context) {
        view.configure(
            audioDeck: audioDeck,
            rgbData: rgbData,
            waveformFPS: waveformFPS,
            durationSec: durationSec,
            pointsPerSec: pointsPerSec,
            beats: beats,
            anchorsSec: anchorsSec,
            cues: cues,
            topRailPt: topRailPt,
            isOverview: isOverview,
            isPlaying: isPlaying,
            onScrub: onScrub,
            onZoom: onZoom
        )
    }
}

private final class UncheckedBox<T>: @unchecked Sendable {
    let value: T
    init(_ value: T) { self.value = value }
}

/// Off-main-thread Metal renderer driven by a dedicated `.userInteractive`
/// `Thread` + `CADisplayLink`. Never touches AppKit or `@MainActor` during
/// frame rendering, so keystrokes, `NSBeep()`, table scrolling, and SwiftUI
/// updates can NEVER stall waveform frame pacing.
private final class MetalWaveformRenderDriver: NSObject, @unchecked Sendable {
    struct RenderState: @unchecked Sendable {
        weak var audioDeck: AudioDeckController?
        var drawableWidth: Int = 0
        var drawableHeight: Int = 0
        var backingScale: CGFloat = 2.0
        var topRailPt: CGFloat = 15
        var waveformFPS: Double = 150.0
        var durationSec: Double = 0
        var pointsPerSec: Double = 95.0
        var isOverview = false
        var isPlaying = false
        var totalCols: UInt32 = 0
        var beatCount: UInt32 = 0
        var anchorCount: UInt32 = 0
        var cueCount: UInt32 = 0
        var colBuffer: MTLBuffer?
        var beatBuffer: MTLBuffer?
        var anchorBuffer: MTLBuffer?
        var cueBuffer: MTLBuffer?
    }

    private let metalLayer: CAMetalLayer
    private let state = OSAllocatedUnfairLock(initialState: RenderState())
    private let renderLock = NSLock()

    private struct ThreadControl: @unchecked Sendable {
        var generation: UInt64 = 0
        var thread: Thread?
        var runLoop: CFRunLoop?
        var displayLink: CADisplayLink?
        var shouldStop = false
    }
    private let ctrl = OSAllocatedUnfairLock(initialState: ThreadControl())

    init(metalLayer: CAMetalLayer) {
        self.metalLayer = metalLayer
        super.init()
    }

    func updateState(_ mutate: (inout RenderState) -> Void) {
        state.withLockUnchecked { mutate(&$0) }
    }

    func start(with link: CADisplayLink, isPlaying: Bool, isOverview: Bool) {
        stop()

        link.preferredFrameRateRange =
            isOverview
            ? CAFrameRateRange(minimum: 30, maximum: 60, preferred: 30)
            : CAFrameRateRange(minimum: 60, maximum: 120, preferred: 120)
        link.isPaused = !isPlaying

        let myGen = ctrl.withLockUnchecked { c -> UInt64 in
            c.generation &+= 1
            c.shouldStop = false
            return c.generation
        }

        let linkBox = UncheckedBox(link)
        let ready = DispatchSemaphore(value: 0)
        let thread = Thread { [weak self, linkBox] in
            guard let self else {
                ready.signal()
                return
            }
            let link = linkBox.value
            let rl = RunLoop.current
            let cfrl = rl.getCFRunLoop()
            let stillCurrent = self.ctrl.withLockUnchecked { c -> Bool in
                guard c.generation == myGen, !c.shouldStop else { return false }
                c.runLoop = cfrl
                c.displayLink = link
                return true
            }
            if !stillCurrent {
                link.invalidate()
                ready.signal()
                return
            }
            link.add(to: rl, forMode: .common)
            ready.signal()

            // Render one immediate initial frame on this thread.
            self.renderFrame(at: nil)

            while true {
                let done = self.ctrl.withLockUnchecked { $0.shouldStop || $0.generation != myGen }
                if done { break }
                autoreleasepool {
                    _ = rl.run(mode: .default, before: Date.distantFuture)
                }
            }

            link.invalidate()
            self.ctrl.withLockUnchecked { c in
                if c.generation == myGen {
                    c.displayLink = nil
                    c.runLoop = nil
                    c.thread = nil
                }
            }
        }
        thread.name =
            isOverview
            ? "com.alluja.rekord-ripper.metal-overview"
            : "com.alluja.rekord-ripper.metal-detail"
        thread.qualityOfService = .userInteractive
        ctrl.withLockUnchecked { c in
            if c.generation == myGen {
                c.thread = thread
            }
        }
        thread.start()
        _ = ready.wait(timeout: .now() + 1.0)
    }

    func stop() {
        let rl = ctrl.withLockUnchecked { c -> CFRunLoop? in
            c.generation &+= 1
            c.shouldStop = true
            let old = c.runLoop
            c.runLoop = nil
            c.thread = nil
            c.displayLink = nil
            return old
        }
        if let rl {
            CFRunLoopStop(rl)
        }
    }

    func setPlaybackState(isPlaying: Bool, isOverview: Bool) {
        let (thread, rl) = ctrl.withLockUnchecked { ($0.thread, $0.runLoop) }
        if let thread, thread.isExecuting {
            perform(
                #selector(applyPlaybackStateOnRenderThread),
                on: thread,
                with: nil,
                waitUntilDone: false
            )
            if let rl { CFRunLoopWakeUp(rl) }
        }
        _ = (isPlaying, isOverview)
    }

    func requestRender() {
        let (thread, rl) = ctrl.withLockUnchecked { ($0.thread, $0.runLoop) }
        if let thread, thread.isExecuting {
            perform(#selector(renderOnceOnRenderThread), on: thread, with: nil, waitUntilDone: false)
            if let rl { CFRunLoopWakeUp(rl) }
        }
    }

    @objc private func applyPlaybackStateOnRenderThread() {
        let (playing, overview) = state.withLockUnchecked { ($0.isPlaying, $0.isOverview) }
        let link = ctrl.withLockUnchecked { $0.displayLink }
        if let link {
            link.preferredFrameRateRange =
                overview
                ? CAFrameRateRange(minimum: 30, maximum: 60, preferred: 30)
                : CAFrameRateRange(minimum: 60, maximum: 120, preferred: 120)
            link.isPaused = !playing
        }
        renderFrame(at: nil)
    }

    /// Synchronously encodes and presents one frame at the new `drawableSize`
    /// inside `CALayerDelegate.display(_:)`. Uses `presentsWithTransaction = true`
    /// only during `inLiveResize` (where AppKit guarantees an active display
    /// transaction) so window dragging is lockstep with zero flicker.
    func renderForResize(inLiveResize: Bool) {
        renderFrame(at: nil, synchronousPresent: inLiveResize)
    }

    func finishLiveResize() {
        renderLock.lock()
        metalLayer.presentsWithTransaction = false
        renderLock.unlock()
        requestRender()
    }

    @objc private func renderOnceOnRenderThread() {
        renderFrame(at: nil)
    }

    @objc func onDisplayLink(_ link: CADisplayLink) {
        renderFrame(at: link.targetTimestamp)
    }

    private func renderFrame(at targetTimestamp: CFTimeInterval?, synchronousPresent: Bool = false) {
        renderLock.lock()
        defer { renderLock.unlock() }

        let snap = state.withLock { $0 }
        guard snap.drawableWidth > 0, snap.drawableHeight > 0,
            let pipeline = WaveformMetalPipeline.shared.pipelineState,
            let queue = WaveformMetalPipeline.shared.commandQueue
        else { return }

        let targetSize = CGSize(width: snap.drawableWidth, height: snap.drawableHeight)
        if metalLayer.drawableSize != targetSize {
            metalLayer.drawableSize = targetSize
        }
        if metalLayer.presentsWithTransaction != synchronousPresent {
            metalLayer.presentsWithTransaction = synchronousPresent
        }

        guard let drawable = metalLayer.nextDrawable(),
            let cmd = queue.makeCommandBuffer()
        else { return }

        let playhead = snap.audioDeck?.threadSafePlayheadSec(at: targetTimestamp) ?? 0
        let tempCue = snap.audioDeck?.threadSafeCueSec() ?? -1.0
        // Compute visible window from constant points-per-second so resizing the
        // window reveals more/less waveform without stretching or squishing zoom.
        let widthPt = max(1.0, Double(drawable.texture.width) / max(Double(snap.backingScale), 1.0))
        let visibleDur = max(0.5, widthPt / max(snap.pointsPerSec, 1.0))
        let halfWin = visibleDur * 0.5
        let tMin = snap.isOverview ? 0.0 : (playhead - halfWin)
        let tMax = snap.isOverview ? max(snap.durationSec, 1.0) : (playhead + halfWin)

        let pass = MTLRenderPassDescriptor()
        pass.colorAttachments[0].texture = drawable.texture
        pass.colorAttachments[0].loadAction = .clear
        pass.colorAttachments[0].storeAction = .store
        pass.colorAttachments[0].clearColor = MTLClearColor(red: 0.032, green: 0.038, blue: 0.050, alpha: 1)

        guard let enc = cmd.makeRenderCommandEncoder(descriptor: pass) else { return }
        enc.setRenderPipelineState(pipeline)

        let scale = Float(snap.backingScale)
        var uniforms = WaveformUniforms(
            viewportWidth: Float(drawable.texture.width),
            viewportHeight: Float(drawable.texture.height),
            topRailPx: Float(snap.topRailPt) * scale,
            backingScale: scale,
            tMin: Float(tMin),
            tMax: Float(tMax),
            playheadSec: Float(playhead),
            durationSec: Float(snap.durationSec),
            visibleDurationSec: Float(visibleDur),
            waveformFPS: Float(snap.waveformFPS),
            totalCols: snap.totalCols,
            beatCount: snap.beatCount,
            anchorCount: snap.anchorCount,
            cueCount: snap.cueCount,
            isOverview: snap.isOverview ? 1 : 0,
            tempCueSec: Float(tempCue)
        )
        enc.setFragmentBytes(&uniforms, length: MemoryLayout<WaveformUniforms>.stride, index: 0)

        var dummy: UInt32 = 0
        if let buf = snap.colBuffer {
            enc.setFragmentBuffer(buf, offset: 0, index: 1)
        } else {
            enc.setFragmentBytes(&dummy, length: 4, index: 1)
        }
        if let buf = snap.beatBuffer {
            enc.setFragmentBuffer(buf, offset: 0, index: 2)
        } else {
            enc.setFragmentBytes(&dummy, length: 4, index: 2)
        }
        if let buf = snap.anchorBuffer {
            enc.setFragmentBuffer(buf, offset: 0, index: 3)
        } else {
            enc.setFragmentBytes(&dummy, length: 4, index: 3)
        }
        if let buf = snap.cueBuffer {
            enc.setFragmentBuffer(buf, offset: 0, index: 4)
        } else {
            enc.setFragmentBytes(&dummy, length: 4, index: 4)
        }

        enc.drawPrimitives(type: .triangle, vertexStart: 0, vertexCount: 3)
        enc.endEncoding()
        if synchronousPresent {
            cmd.commit()
            cmd.waitUntilScheduled()
            drawable.present()
        } else {
            cmd.present(drawable)
            cmd.commit()
        }
    }
}

final class MetalWaveformNSView: NSView, CALayerDelegate {
    private let metalLayer = CAMetalLayer()
    private lazy var driver = MetalWaveformRenderDriver(metalLayer: metalLayer)

    private weak var audioDeck: AudioDeckController?
    private var onScrub: ((Double) -> Void)?
    private var onZoom: ((Double) -> Void)?

    private var lastRGBCount = -1
    private var lastRGBSig: UInt64 = 0
    private var lastBeats: [DecodedBeat] = []
    private var lastAnchors: [Double] = []
    private var lastCues: [CueMark] = []

    private var waveformFPS: Double = 150.0
    private var durationSec: Double = 0
    private var pointsPerSec: Double = 95.0
    private var topRailPt: CGFloat = 15
    private var isOverview = false
    private var lastDrawableWidth = 0
    private var lastDrawableHeight = 0
    private var lastBackingScale: CGFloat = 0
    private var isPlaying = false

    private var dragStartX: CGFloat = 0
    private var dragStartSec: Double = 0

    override init(frame frameRect: NSRect) {
        super.init(frame: frameRect)
        setContentHuggingPriority(.defaultLow, for: .horizontal)
        setContentHuggingPriority(.defaultLow, for: .vertical)
        setContentCompressionResistancePriority(.defaultLow, for: .horizontal)
        setContentCompressionResistancePriority(.defaultLow, for: .vertical)
        metalLayer.device = WaveformMetalPipeline.shared.device
        metalLayer.pixelFormat = .bgra8Unorm
        metalLayer.framebufferOnly = true
        metalLayer.isOpaque = true
        metalLayer.presentsWithTransaction = false
        metalLayer.displaySyncEnabled = true
        metalLayer.maximumDrawableCount = 3
        metalLayer.contentsGravity = .center
        metalLayer.masksToBounds = true
        metalLayer.backgroundColor = CGColor(red: 0.032, green: 0.038, blue: 0.050, alpha: 1.0)
        metalLayer.actions = [
            "bounds": NSNull(),
            "position": NSNull(),
            "frame": NSNull(),
            "contents": NSNull(),
            "drawableSize": NSNull(),
            "contentsScale": NSNull(),
        ]
        wantsLayer = true
        layerContentsRedrawPolicy = .duringViewResize
        layerContentsPlacement = .center
    }

    required init?(coder: NSCoder) { fatalError("init(coder:) has not been implemented") }

    override func makeBackingLayer() -> CALayer {
        metalLayer
    }

    nonisolated func display(_ layer: CALayer) {
        MainActor.assumeIsolated {
            syncDrawableSize()
            if window != nil {
                driver.renderForResize(inLiveResize: inLiveResize)
            }
        }
    }

    override func viewDidEndLiveResize() {
        super.viewDidEndLiveResize()
        syncDrawableSize()
        driver.finishLiveResize()
    }

    override var intrinsicContentSize: NSSize {
        NSSize(width: NSView.noIntrinsicMetric, height: NSView.noIntrinsicMetric)
    }

    override func viewDidMoveToWindow() {
        super.viewDidMoveToWindow()
        driver.stop()
        if window != nil {
            if let deck = audioDeck {
                let renderDriver = driver
                deck.addScrubListener(self) {
                    renderDriver.requestRender()
                }
            }
            syncDrawableSize()
            let link = self.displayLink(
                target: driver, selector: #selector(MetalWaveformRenderDriver.onDisplayLink(_:)))
            driver.start(with: link, isPlaying: isPlaying, isOverview: isOverview)
            needsDisplay = true
        }
    }

    override func viewWillMove(toWindow newWindow: NSWindow?) {
        if newWindow == nil {
            driver.stop()
            audioDeck?.removeScrubListener(self)
        }
        super.viewWillMove(toWindow: newWindow)
    }

    override func setFrameSize(_ newSize: NSSize) {
        super.setFrameSize(newSize)
        if syncDrawableSize() {
            needsDisplay = true
        }
    }

    override func layout() {
        super.layout()
        if syncDrawableSize() {
            needsDisplay = true
        }
    }

    override func viewDidChangeBackingProperties() {
        super.viewDidChangeBackingProperties()
        if syncDrawableSize() {
            needsDisplay = true
        }
    }

    func configure(
        audioDeck: AudioDeckController,
        rgbData: [UInt8],
        waveformFPS: Double,
        durationSec: Double,
        pointsPerSec: Double,
        beats: [DecodedBeat],
        anchorsSec: [Double],
        cues: [CueMark],
        topRailPt: CGFloat,
        isOverview: Bool,
        isPlaying: Bool,
        onScrub: @escaping (Double) -> Void,
        onZoom: ((Double) -> Void)?
    ) {
        if self.audioDeck !== audioDeck {
            self.audioDeck?.removeScrubListener(self)
            self.audioDeck = audioDeck
            let renderDriver = driver
            driver.updateState { $0.audioDeck = audioDeck }
            audioDeck.addScrubListener(self) {
                renderDriver.requestRender()
            }
        }
        self.onScrub = onScrub
        self.onZoom = onZoom

        var dirty = false
        var playbackChanged = false

        let rgbSig = Self.quickSignature(rgbData)
        if rgbData.count != lastRGBCount || rgbSig != lastRGBSig {
            lastRGBCount = rgbData.count
            lastRGBSig = rgbSig
            uploadColumns(rgbData)
            dirty = true
        }
        if beats != lastBeats {
            lastBeats = beats
            uploadBeats(beats)
            dirty = true
        }
        if anchorsSec != lastAnchors {
            lastAnchors = anchorsSec
            uploadAnchors(anchorsSec)
            dirty = true
        }
        if cues != lastCues {
            lastCues = cues
            uploadCues(cues)
            dirty = true
        }

        if waveformFPS != self.waveformFPS
            || durationSec != self.durationSec
            || pointsPerSec != self.pointsPerSec
            || topRailPt != self.topRailPt
            || isOverview != self.isOverview
            || isPlaying != self.isPlaying
        {
            if isPlaying != self.isPlaying || isOverview != self.isOverview {
                playbackChanged = true
            }
            self.waveformFPS = waveformFPS
            self.durationSec = durationSec
            self.pointsPerSec = pointsPerSec
            self.topRailPt = topRailPt
            self.isOverview = isOverview
            metalLayer.contentsGravity = isOverview ? .resize : .center
            layerContentsPlacement = isOverview ? .scaleAxesIndependently : .center
            self.isPlaying = isPlaying
            driver.updateState {
                $0.waveformFPS = waveformFPS
                $0.durationSec = durationSec
                $0.pointsPerSec = pointsPerSec
                $0.topRailPt = topRailPt
                $0.isOverview = isOverview
                $0.isPlaying = isPlaying
            }
            dirty = true
        }

        if dirty || playbackChanged {
            syncDrawableSize()
        }
        if playbackChanged {
            driver.setPlaybackState(isPlaying: isPlaying, isOverview: isOverview)
            if window != nil && !isPlaying {
                needsDisplay = true
            }
        } else if dirty {
            if window != nil && !isPlaying {
                needsDisplay = true
            }
            driver.requestRender()
        }
    }

    // MARK: - Direct AppKit Scrubbing & Zoom (Zero SwiftUI Latency)

    override func mouseDown(with event: NSEvent) {
        let pt = convert(event.locationInWindow, from: nil)
        if isOverview {
            let target = overviewSec(for: pt.x)
            audioDeck?.beginScrub(at: target)
            audioDeck?.updateScrub(to: target)
        } else {
            dragStartX = pt.x
            dragStartSec = audioDeck?.threadSafePlayheadSec() ?? 0
            audioDeck?.beginScrub(at: dragStartSec)
        }
    }

    override func mouseDragged(with event: NSEvent) {
        let pt = convert(event.locationInWindow, from: nil)
        if isOverview {
            audioDeck?.updateScrub(to: overviewSec(for: pt.x))
        } else {
            let secPerPt = 1.0 / max(pointsPerSec, 1.0)
            let target = dragStartSec - Double(pt.x - dragStartX) * secPerPt
            let clamped = max(0, min(target, max(durationSec, 0)))
            audioDeck?.updateScrub(to: clamped)
        }
    }

    override func mouseUp(with event: NSEvent) {
        audioDeck?.endScrub()
        super.mouseUp(with: event)
    }

    override func scrollWheel(with event: NSEvent) {
        if !isOverview {
            let dx = Double(event.scrollingDeltaX)
            let dy = Double(event.scrollingDeltaY)
            // Horizontal two-finger trackpad pan scrubs directly with zero inertial overrun.
            if !event.modifierFlags.contains(.option), abs(dx) >= abs(dy) {
                if event.phase == .began {
                    let cur = audioDeck?.threadSafePlayheadSec() ?? 0
                    audioDeck?.beginScrub(at: cur)
                }
                if event.phase == .began || event.phase == .changed
                    || (event.phase.isEmpty && event.momentumPhase.isEmpty)
                {
                    if abs(dx) > 0.05 {
                        let cur = audioDeck?.threadSafePlayheadSec() ?? 0
                        let next = max(0, min(cur - dx / max(pointsPerSec, 1.0), max(durationSec, 0)))
                        audioDeck?.updateScrub(to: next)
                    }
                }
                if event.phase == .ended || event.phase == .cancelled {
                    audioDeck?.endScrub()
                }
                return
            }
            if let onZoom, event.modifierFlags.contains(.option) || abs(dy) > abs(dx) {
                if abs(dy) > 0.1 {
                    let factor = exp(dy * 0.015)
                    let next = max(25.0, min(400.0, pointsPerSec * factor))
                    onZoom(next)
                    return
                }
            }
        }
        super.scrollWheel(with: event)
    }

    override func magnify(with event: NSEvent) {
        if !isOverview, let onZoom {
            let factor = max(0.2, 1.0 + Double(event.magnification))
            let next = max(25.0, min(400.0, pointsPerSec * factor))
            onZoom(next)
            return
        }
        super.magnify(with: event)
    }

    private func overviewSec(for x: CGFloat) -> Double {
        let frac = max(0, min(Double(x / max(bounds.width, 1)), 1))
        return frac * max(durationSec, 0)
    }

    // MARK: - GPU Buffer Uploads

    private static func quickSignature(_ bytes: [UInt8]) -> UInt64 {
        guard !bytes.isEmpty else { return 0 }
        var h: UInt64 = UInt64(bytes.count) &* 0x9E37_79B9_7F4A_7C15
        let step = max(1, bytes.count / 64)
        var i = 0
        while i < bytes.count {
            h = (h ^ UInt64(bytes[i])) &* 0x1000_0000_01B3
            i += step
        }
        return h
    }

    private func uploadColumns(_ rgb: [UInt8]) {
        guard let device = WaveformMetalPipeline.shared.device else {
            driver.updateState {
                $0.colBuffer = nil
                $0.totalCols = 0
            }
            return
        }
        let cols = rgb.count / 3
        guard cols > 0 else {
            driver.updateState {
                $0.colBuffer = nil
                $0.totalCols = 0
            }
            return
        }
        var packed = [UInt8](repeating: 255, count: cols * 4)
        for i in 0..<cols {
            let src = i * 3
            let dst = i * 4
            packed[dst] = rgb[src]
            packed[dst + 1] = rgb[src + 1]
            packed[dst + 2] = rgb[src + 2]
        }
        let buf = device.makeBuffer(bytes: packed, length: packed.count, options: .storageModeShared)
        driver.updateState {
            $0.colBuffer = buf
            $0.totalCols = UInt32(cols)
        }
    }

    private func uploadBeats(_ beats: [DecodedBeat]) {
        guard let device = WaveformMetalPipeline.shared.device, !beats.isEmpty else {
            driver.updateState {
                $0.beatBuffer = nil
                $0.beatCount = 0
            }
            return
        }
        var gpu: [BeatGPU] = []
        gpu.reserveCapacity(beats.count)
        var bar: UInt32 = 0
        for b in beats {
            if b.beatNumber == 1 { bar += 1 }
            gpu.append(
                BeatGPU(
                    timeSec: Float(b.timeSec),
                    beatNumber: UInt32(b.beatNumber),
                    barNumber: bar
                ))
        }
        let buf = device.makeBuffer(
            bytes: gpu,
            length: gpu.count * MemoryLayout<BeatGPU>.stride,
            options: .storageModeShared
        )
        let count = UInt32(gpu.count)
        driver.updateState {
            $0.beatBuffer = buf
            $0.beatCount = count
        }
    }

    private func uploadAnchors(_ anchors: [Double]) {
        guard let device = WaveformMetalPipeline.shared.device, !anchors.isEmpty else {
            driver.updateState {
                $0.anchorBuffer = nil
                $0.anchorCount = 0
            }
            return
        }
        let floats = anchors.map(Float.init)
        let buf = device.makeBuffer(
            bytes: floats,
            length: floats.count * MemoryLayout<Float>.stride,
            options: .storageModeShared
        )
        let count = UInt32(floats.count)
        driver.updateState {
            $0.anchorBuffer = buf
            $0.anchorCount = count
        }
    }

    private func uploadCues(_ cues: [CueMark]) {
        guard let device = WaveformMetalPipeline.shared.device, !cues.isEmpty else {
            driver.updateState {
                $0.cueBuffer = nil
                $0.cueCount = 0
            }
            return
        }
        let gpu = cues.map {
            let shaderKind = UInt32(CueMark.hotCueSlot(forKind: $0.kind) ?? 0)
            return CueGPU(
                startSec: Float(Double($0.ms) / 1000.0),
                endSec: $0.endMs.map { Float(Double($0) / 1000.0) } ?? -1.0,
                kind: shaderKind
            )
        }
        let buf = device.makeBuffer(
            bytes: gpu,
            length: gpu.count * MemoryLayout<CueGPU>.stride,
            options: .storageModeShared
        )
        let count = UInt32(gpu.count)
        driver.updateState {
            $0.cueBuffer = buf
            $0.cueCount = count
        }
    }

    @discardableResult
    private func syncDrawableSize() -> Bool {
        let scale = window?.backingScaleFactor ?? NSScreen.main?.backingScaleFactor ?? 2.0
        let w = max(0, Int((bounds.width * scale).rounded()))
        let h = max(0, Int((bounds.height * scale).rounded()))
        let changed = (w != lastDrawableWidth || h != lastDrawableHeight || scale != lastBackingScale)
        if !changed { return false }
        lastDrawableWidth = w
        lastDrawableHeight = h
        lastBackingScale = scale
        CATransaction.begin()
        CATransaction.setDisableActions(true)
        metalLayer.contentsScale = scale
        CATransaction.commit()
        driver.updateState {
            $0.backingScale = scale
            $0.drawableWidth = w
            $0.drawableHeight = h
        }
        return w > 0 && h > 0
    }
}
