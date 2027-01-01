//! Dedicated off-main-thread Direct3D 11 waveform renderer hosted inside a
//! WinUI 3 `SwapChainPanel` via `ISwapChainPanelNative::SetSwapChain`.
//!
//! Automatically falls back from `D3D_DRIVER_TYPE_HARDWARE` to
//! `D3D_DRIVER_TYPE_WARP` (full SM 5.0 software rasterizer) so the deck renders
//! smoothly both on bare-metal GPUs and inside UTM/RDP VMs.

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Instant;

use anyhow::{Context, Result, anyhow};
use rekord_ripper::analysis::CueMark;
use rekord_ripper::phaseit::decoder::DecodedBeat;
use windows::Win32::Foundation::{CloseHandle, HANDLE, HMODULE, WAIT_OBJECT_0};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP, D3D_FEATURE_LEVEL_11_0,
    D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_CONSTANT_BUFFER, D3D11_BIND_SHADER_RESOURCE, D3D11_BUFFER_DESC,
    D3D11_CPU_ACCESS_WRITE, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAP_WRITE_DISCARD,
    D3D11_MAPPED_SUBRESOURCE, D3D11_RESOURCE_MISC_BUFFER_STRUCTURED, D3D11_SDK_VERSION,
    D3D11_SHADER_RESOURCE_VIEW_DESC, D3D11_SHADER_RESOURCE_VIEW_DESC_0, D3D11_SUBRESOURCE_DATA,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_USAGE_DYNAMIC, D3D11_VIEWPORT,
    D3D11CreateDevice, ID3D11Buffer, ID3D11Device, ID3D11DeviceContext, ID3D11PixelShader,
    ID3D11RenderTargetView, ID3D11ShaderResourceView, ID3D11Texture2D, ID3D11VertexShader,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_ALPHA_MODE_IGNORE, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_UNKNOWN, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    DXGI_MATRIX_3X2_F, DXGI_SCALING_STRETCH, DXGI_SWAP_CHAIN_DESC1,
    DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT, DXGI_SWAP_EFFECT_FLIP_DISCARD,
    DXGI_USAGE_RENDER_TARGET_OUTPUT, IDXGIDevice, IDXGIFactory2, IDXGISwapChain1, IDXGISwapChain2,
};
use windows::Win32::System::Threading::{CreateEventW, INFINITE, SetEvent, WaitForSingleObject};
use windows::core::Interface;

use crate::audio_deck::{DisplayClock, write_diag_line};

/// Compiled DXBC shader bytecode embedded by `build.rs` via `D3DCompile`.
const VS_BYTECODE: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/waveform_vs.dxbc"));
const PS_BYTECODE: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/waveform_ps.dxbc"));

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct BeatGpu {
    time_sec: f32,
    beat_number: u32,
    bar_number: u32,
    _pad: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct CueGpu {
    start_sec: f32,
    end_sec: f32,
    kind: u32,
    _pad: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct WaveformUniforms {
    viewport_width: f32,
    viewport_height: f32,
    top_rail_px: f32,
    backing_scale: f32,
    t_min: f32,
    t_max: f32,
    playhead_sec: f32,
    duration_sec: f32,
    visible_duration_sec: f32,
    waveform_fps: f32,
    total_cols: u32,
    beat_count: u32,
    anchor_count: u32,
    cue_count: u32,
    is_overview: u32,
    temp_cue_sec: f32,
}

/// CPU-side scene state pushed from the UI thread; uploaded lazily to GPU buffers
/// by the dedicated render thread only when revisions bump.
#[derive(Default)]
struct SharedScene {
    width: u32,
    height: u32,
    scale: f32,
    top_rail_pt: f32,
    waveform_fps: f64,
    duration_sec: f64,
    points_per_sec: f64,
    is_overview: bool,
    is_playing: bool,

    cols_rev: u64,
    packed_cols: Vec<u32>,
    beats_rev: u64,
    beats: Vec<BeatGpu>,
    anchors_rev: u64,
    anchors: Vec<f32>,
    cues_rev: u64,
    cues: Vec<CueGpu>,
}

/// Owned handle to a dedicated D3D11 composition swap chain and render thread.
pub struct WaveformRenderer {
    swap_chain: IDXGISwapChain1,
    scene: Arc<Mutex<SharedScene>>,
    stop_flag: Arc<AtomicBool>,
    wake_event: SendHandle,
    thread: Option<JoinHandle<()>>,
}

struct SendHandle(HANDLE);
unsafe impl Send for SendHandle {}
unsafe impl Sync for SendHandle {}

impl WaveformRenderer {
    /// Create a D3D11 device + composition swap chain ready to attach to a WinUI 3
    /// `SwapChainPanel` via `ISwapChainPanelNative::SetSwapChain(renderer.swap_chain())`.
    pub fn new(
        clock: DisplayClock,
        is_overview: bool,
        width: u32,
        height: u32,
        scale: f32,
    ) -> Result<Self> {
        let (device, context) = create_d3d11_device()?;
        let width = width.max(2);
        let height = height.max(2);
        let scale = scale.max(1.0);

        let swap_chain = create_composition_swap_chain(&device, width, height, scale)?;
        let swap_chain2: IDXGISwapChain2 = swap_chain
            .cast()
            .context("cast swap chain to IDXGISwapChain2")?;
        let latency_waitable = unsafe {
            let _ = swap_chain2.SetMaximumFrameLatency(1);
            swap_chain2.GetFrameLatencyWaitableObject()
        };

        let vs = unsafe {
            let mut out = None;
            device
                .CreateVertexShader(VS_BYTECODE, None, Some(&mut out))
                .context("CreateVertexShader")?;
            out.ok_or_else(|| anyhow!("vertex shader null"))?
        };
        let ps = unsafe {
            let mut out = None;
            device
                .CreatePixelShader(PS_BYTECODE, None, Some(&mut out))
                .context("CreatePixelShader")?;
            out.ok_or_else(|| anyhow!("pixel shader null"))?
        };

        let cbuf = create_constant_buffer(&device)?;
        let wake_raw = unsafe { CreateEventW(None, false, true, None).context("CreateEventW")? };
        let wake_event = SendHandle(wake_raw);

        let scene = Arc::new(Mutex::new(SharedScene {
            width,
            height,
            scale,
            top_rail_pt: 15.0,
            waveform_fps: 150.0,
            duration_sec: 0.0,
            points_per_sec: 95.0,
            is_overview,
            is_playing: false,
            ..Default::default()
        }));
        let stop_flag = Arc::new(AtomicBool::new(false));

        let thread_scene = Arc::clone(&scene);
        let thread_stop = Arc::clone(&stop_flag);
        let thread_sc = swap_chain.clone();
        let thread_wake = SendHandle(wake_raw);
        let thread_latency = SendHandle(latency_waitable);

        let name = if is_overview {
            "rekord-ripper-d3d11-overview"
        } else {
            "rekord-ripper-d3d11-detail"
        };
        let thread = thread::Builder::new()
            .name(name.into())
            .spawn(move || {
                render_loop(
                    device,
                    context,
                    thread_sc,
                    vs,
                    ps,
                    cbuf,
                    clock,
                    thread_scene,
                    thread_stop,
                    thread_wake,
                    thread_latency,
                );
            })
            .context("spawn D3D11 waveform render thread")?;

        Ok(Self {
            swap_chain,
            scene,
            stop_flag,
            wake_event,
            thread: Some(thread),
        })
    }

    /// Underlying `IDXGISwapChain1` to bind onto WinUI 3's `ISwapChainPanelNative::SetSwapChain`.
    #[allow(dead_code)]
    pub fn swap_chain(&self) -> &IDXGISwapChain1 {
        &self.swap_chain
    }

    /// Transfer an owned COM reference to `windows_core::IUnknown` (0.101) for
    /// `windows_reactor::ElementRef<SwapChainPanel>::request_set_swap_chain`.
    pub fn swap_chain_as_reactor_unknown(&self) -> windows_core::IUnknown {
        let raw = self.swap_chain.clone().into_raw();
        unsafe { windows_core::Interface::from_raw(raw) }
    }

    /// Resize the composition swap chain to match the `SwapChainPanel`'s physical pixel size.
    pub fn resize(&self, width: u32, height: u32, scale: f32) {
        {
            let mut s = self.scene.lock().unwrap_or_else(|e| e.into_inner());
            s.width = width.max(2);
            s.height = height.max(2);
            s.scale = scale.max(1.0);
        }
        self.request_render();
    }

    pub fn set_playback_state(&self, is_playing: bool) {
        {
            let mut s = self.scene.lock().unwrap_or_else(|e| e.into_inner());
            s.is_playing = is_playing;
        }
        self.request_render();
    }

    pub fn set_zoom(&self, points_per_sec: f64) {
        {
            let mut s = self.scene.lock().unwrap_or_else(|e| e.into_inner());
            s.points_per_sec = points_per_sec.clamp(25.0, 400.0);
        }
        self.request_render();
    }

    /// Upload new 3-band RGB waveform columns (3 bytes per column: low, mid, high).
    pub fn set_waveform(&self, rgb_bytes: &[u8], fps: f64, duration_sec: f64) {
        let col_count = rgb_bytes.len() / 3;
        let mut packed = Vec::with_capacity(col_count);
        for chunk in rgb_bytes.chunks_exact(3) {
            packed.push((chunk[0] as u32) | ((chunk[1] as u32) << 8) | ((chunk[2] as u32) << 16));
        }
        {
            let mut s = self.scene.lock().unwrap_or_else(|e| e.into_inner());
            s.packed_cols = packed;
            s.waveform_fps = fps.max(1.0);
            s.duration_sec = duration_sec.max(0.0);
            s.cols_rev = s.cols_rev.wrapping_add(1);
        }
        self.request_render();
    }

    pub fn set_beats(&self, beats: &[DecodedBeat]) {
        let mut gpu = Vec::with_capacity(beats.len());
        let mut bar_num: u32 = 0;
        for b in beats {
            if b.beat_number == 1 {
                bar_num += 1;
            }
            gpu.push(BeatGpu {
                time_sec: b.time_sec as f32,
                beat_number: b.beat_number as u32,
                bar_number: bar_num.max(1),
                _pad: 0,
            });
        }
        {
            let mut s = self.scene.lock().unwrap_or_else(|e| e.into_inner());
            s.beats = gpu;
            s.beats_rev = s.beats_rev.wrapping_add(1);
        }
        self.request_render();
    }

    pub fn set_anchors(&self, anchors_sec: &[f64]) {
        let gpu: Vec<f32> = anchors_sec.iter().map(|&a| a as f32).collect();
        {
            let mut s = self.scene.lock().unwrap_or_else(|e| e.into_inner());
            s.anchors = gpu;
            s.anchors_rev = s.anchors_rev.wrapping_add(1);
        }
        self.request_render();
    }

    pub fn set_cues(&self, cues: &[CueMark]) {
        let gpu: Vec<CueGpu> = cues
            .iter()
            .map(|c| {
                // Map djmdCue.Kind (0=mem, 1..3=A..C, 5..9=D..H) -> shader kind (0=mem, 1..8=A..H).
                let slot = match c.kind {
                    1..=3 => c.kind as u32,
                    5..=9 => (c.kind - 1) as u32,
                    _ => 0,
                };
                CueGpu {
                    start_sec: (c.ms as f64 / 1000.0) as f32,
                    end_sec: c.end_ms.map(|e| (e as f64 / 1000.0) as f32).unwrap_or(-1.0),
                    kind: slot,
                    _pad: 0,
                }
            })
            .collect();
        {
            let mut s = self.scene.lock().unwrap_or_else(|e| e.into_inner());
            s.cues = gpu;
            s.cues_rev = s.cues_rev.wrapping_add(1);
        }
        self.request_render();
    }

    pub fn request_render(&self) {
        unsafe {
            let _ = SetEvent(self.wake_event.0);
        }
    }
}

impl Drop for WaveformRenderer {
    fn drop(&mut self) {
        self.stop_flag.store(true, Ordering::Release);
        self.request_render();
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
        unsafe {
            let _ = CloseHandle(self.wake_event.0);
        }
    }
}

fn create_d3d11_device() -> Result<(ID3D11Device, ID3D11DeviceContext)> {
    let levels = [D3D_FEATURE_LEVEL_11_0];
    let force_warp = std::env::var_os("REKORD_FORCE_WARP").is_some();
    let drivers: &[windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE] = if force_warp {
        &[D3D_DRIVER_TYPE_WARP]
    } else {
        &[D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP]
    };
    for &driver in drivers {
        let mut device = None;
        let mut context = None;
        let hr = unsafe {
            D3D11CreateDevice(
                None,
                driver,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                Some(&levels),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
        };
        if hr.is_ok()
            && let (Some(d), Some(c)) = (device, context)
        {
            eprintln!(
                "[d3d11] initialized driver={}",
                if driver == D3D_DRIVER_TYPE_WARP {
                    "WARP"
                } else {
                    "HARDWARE"
                }
            );
            return Ok((d, c));
        }
    }
    Err(anyhow!(
        "Failed to initialize Direct3D 11 device (both Hardware and WARP unavailable)"
    ))
}

fn create_composition_swap_chain(
    device: &ID3D11Device,
    width: u32,
    height: u32,
    scale: f32,
) -> Result<IDXGISwapChain1> {
    let dxgi_device: IDXGIDevice = device.cast()?;
    let adapter = unsafe { dxgi_device.GetAdapter()? };
    let factory: IDXGIFactory2 = unsafe { adapter.GetParent()? };

    let desc = DXGI_SWAP_CHAIN_DESC1 {
        Width: width,
        Height: height,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        Stereo: false.into(),
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
        BufferCount: 2,
        Scaling: DXGI_SCALING_STRETCH,
        SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
        AlphaMode: DXGI_ALPHA_MODE_IGNORE,
        Flags: DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT.0 as u32,
    };

    let swap_chain = unsafe {
        factory
            .CreateSwapChainForComposition(device, &desc, None)
            .context("CreateSwapChainForComposition")?
    };
    apply_inverse_scale(&swap_chain, scale);
    Ok(swap_chain)
}

fn apply_inverse_scale(swap_chain: &IDXGISwapChain1, scale: f32) {
    if let Ok(sc2) = swap_chain.cast::<IDXGISwapChain2>() {
        let inv = 1.0 / scale.max(1.0);
        let mat = DXGI_MATRIX_3X2_F {
            _11: inv,
            _12: 0.0,
            _21: 0.0,
            _22: inv,
            _31: 0.0,
            _32: 0.0,
        };
        unsafe {
            let _ = sc2.SetMatrixTransform(&mat);
        }
    }
}

fn create_constant_buffer(device: &ID3D11Device) -> Result<ID3D11Buffer> {
    let desc = D3D11_BUFFER_DESC {
        ByteWidth: ((std::mem::size_of::<WaveformUniforms>() + 15) & !15) as u32,
        Usage: D3D11_USAGE_DYNAMIC,
        BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
        CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
        MiscFlags: 0,
        StructureByteStride: 0,
    };
    let mut out = None;
    unsafe {
        device
            .CreateBuffer(&desc, None, Some(&mut out))
            .context("CreateBuffer (uniforms)")?;
    }
    out.ok_or_else(|| anyhow!("uniform buffer null"))
}

fn create_structured_srv<T>(
    device: &ID3D11Device,
    data: &[T],
) -> Result<(ID3D11Buffer, ID3D11ShaderResourceView)> {
    let stride = std::mem::size_of::<T>() as u32;
    let dummy_bytes: Vec<u8>;
    let (ptr, count) = if data.is_empty() {
        dummy_bytes = vec![0u8; stride as usize];
        (dummy_bytes.as_ptr() as *const c_void, 1u32)
    } else {
        (data.as_ptr() as *const c_void, data.len() as u32)
    };
    let desc = D3D11_BUFFER_DESC {
        ByteWidth: stride * count,
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: D3D11_RESOURCE_MISC_BUFFER_STRUCTURED.0 as u32,
        StructureByteStride: stride,
    };
    let init = D3D11_SUBRESOURCE_DATA {
        pSysMem: ptr,
        SysMemPitch: 0,
        SysMemSlicePitch: 0,
    };
    let mut buf = None;
    unsafe {
        device.CreateBuffer(&desc, Some(&init), Some(&mut buf))?;
    }
    let buf = buf.ok_or_else(|| anyhow!("structured buffer null"))?;

    let mut srv_desc = D3D11_SHADER_RESOURCE_VIEW_DESC {
        Format: DXGI_FORMAT_UNKNOWN,
        ViewDimension: windows::Win32::Graphics::Direct3D::D3D11_SRV_DIMENSION_BUFFER,
        Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0::default(),
    };
    srv_desc.Anonymous.Buffer.Anonymous1.FirstElement = 0;
    srv_desc.Anonymous.Buffer.Anonymous2.NumElements = count;

    let mut srv = None;
    unsafe {
        device.CreateShaderResourceView(&buf, Some(&srv_desc), Some(&mut srv))?;
    }
    let srv = srv.ok_or_else(|| anyhow!("srv null"))?;
    Ok((buf, srv))
}

fn create_rtv(
    device: &ID3D11Device,
    swap_chain: &IDXGISwapChain1,
) -> Result<ID3D11RenderTargetView> {
    let backbuffer: ID3D11Texture2D = unsafe { swap_chain.GetBuffer(0)? };
    let mut rtv = None;
    unsafe {
        device.CreateRenderTargetView(&backbuffer, None, Some(&mut rtv))?;
    }
    rtv.ok_or_else(|| anyhow!("RTV null"))
}

#[allow(clippy::too_many_arguments)]
fn render_loop(
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    swap_chain: IDXGISwapChain1,
    vs: ID3D11VertexShader,
    ps: ID3D11PixelShader,
    cbuf: ID3D11Buffer,
    clock: DisplayClock,
    scene: Arc<Mutex<SharedScene>>,
    stop_flag: Arc<AtomicBool>,
    wake_event: SendHandle,
    latency_waitable: SendHandle,
) {
    let mut rtv = create_rtv(&device, &swap_chain).ok();
    let mut cur_w = 0u32;
    let mut cur_h = 0u32;
    let mut cur_scale = 1.0f32;
    if let Ok(tex) = unsafe { swap_chain.GetBuffer::<ID3D11Texture2D>(0) } {
        let mut td = D3D11_TEXTURE2D_DESC::default();
        unsafe { tex.GetDesc(&mut td) };
        cur_w = td.Width;
        cur_h = td.Height;
    }

    let mut cols_rev = u64::MAX;
    let mut beats_rev = u64::MAX;
    let mut anchors_rev = u64::MAX;
    let mut cues_rev = u64::MAX;

    let mut cols_res = create_structured_srv::<u32>(&device, &[]).ok();
    let mut beats_res = create_structured_srv::<BeatGpu>(&device, &[]).ok();
    let mut anchors_res = create_structured_srv::<f32>(&device, &[]).ok();
    let mut cues_res = create_structured_srv::<CueGpu>(&device, &[]).ok();
    let mut was_playing = false;
    let mut play_frame_count: u64 = 0;

    while !stop_flag.load(Ordering::Acquire) {
        let (
            w,
            h,
            scale,
            top_rail_pt,
            waveform_fps,
            duration_sec,
            points_per_sec,
            is_overview,
            is_playing,
            total_cols,
            beat_count,
            anchor_count,
            cue_count,
        ) = {
            let s = scene.lock().unwrap_or_else(|e| e.into_inner());
            if s.cols_rev != cols_rev {
                cols_res = create_structured_srv(&device, &s.packed_cols).ok();
                cols_rev = s.cols_rev;
            }
            if s.beats_rev != beats_rev {
                beats_res = create_structured_srv(&device, &s.beats).ok();
                beats_rev = s.beats_rev;
            }
            if s.anchors_rev != anchors_rev {
                anchors_res = create_structured_srv(&device, &s.anchors).ok();
                anchors_rev = s.anchors_rev;
            }
            if s.cues_rev != cues_rev {
                cues_res = create_structured_srv(&device, &s.cues).ok();
                cues_rev = s.cues_rev;
            }
            (
                s.width,
                s.height,
                s.scale,
                s.top_rail_pt,
                s.waveform_fps,
                s.duration_sec,
                s.points_per_sec,
                s.is_overview,
                s.is_playing || clock.is_playing(),
                s.packed_cols.len() as u32,
                s.beats.len() as u32,
                s.anchors.len() as u32,
                s.cues.len() as u32,
            )
        };

        if w != cur_w || h != cur_h {
            drop(rtv.take());
            unsafe {
                context.OMSetRenderTargets(None, None);
                let _ = swap_chain.ResizeBuffers(
                    0,
                    w,
                    h,
                    DXGI_FORMAT_UNKNOWN,
                    DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT,
                );
            }
            rtv = create_rtv(&device, &swap_chain).ok();
            cur_w = w;
            cur_h = h;
        }
        if (scale - cur_scale).abs() > 0.001 {
            apply_inverse_scale(&swap_chain, scale);
            cur_scale = scale;
        }

        if let Some(ref target) = rtv {
            // Strict 1:1 DXGI waitable-object discipline: consume EXACTLY ONE
            // `latency_waitable` token before EVERY `Present()` (playing OR paused!)
            // and never mix it with `wake_event`. Otherwise every pause/scrub leaks a
            // semaphore count, letting subsequent plays blast queued frames into DWM!
            let wait_t0 = Instant::now();
            let wait_rc = unsafe { WaitForSingleObject(latency_waitable.0, 100) };
            let wait_ms = wait_t0.elapsed().as_secs_f64() * 1000.0;
            if stop_flag.load(Ordering::Acquire) {
                break;
            }
            if wait_rc != WAIT_OBJECT_0 {
                // Swap chain not yet presented by DWM (e.g. hidden/minimized); never call
                // `Present()` without consuming a latency token. If paused, sleep on `wake_event`.
                if !is_playing {
                    let rc = unsafe { WaitForSingleObject(wake_event.0, INFINITE) };
                    if rc != WAIT_OBJECT_0 {
                        break;
                    }
                }
                continue;
            }

            let playhead = clock.playhead_sec();
            let temp_cue = clock.cue_sec();
            let width_pt = (w as f64 / scale.max(1.0) as f64).max(1.0);
            let visible_dur = (width_pt / points_per_sec.max(1.0)).max(0.5);
            let half_win = visible_dur * 0.5;
            let t_min = if is_overview {
                0.0
            } else {
                playhead - half_win
            };
            let t_max = if is_overview {
                duration_sec.max(1.0)
            } else {
                playhead + half_win
            };

            let uniforms = WaveformUniforms {
                viewport_width: w as f32,
                viewport_height: h as f32,
                top_rail_px: top_rail_pt * scale,
                backing_scale: scale,
                t_min: t_min as f32,
                t_max: t_max as f32,
                playhead_sec: playhead as f32,
                duration_sec: duration_sec as f32,
                visible_duration_sec: visible_dur as f32,
                waveform_fps: waveform_fps as f32,
                total_cols,
                beat_count,
                anchor_count,
                cue_count,
                is_overview: if is_overview { 1 } else { 0 },
                temp_cue_sec: temp_cue as f32,
            };

            let present_t0 = Instant::now();
            unsafe {
                let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                if context
                    .Map(&cbuf, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut mapped))
                    .is_ok()
                {
                    std::ptr::copy_nonoverlapping(
                        &uniforms as *const WaveformUniforms,
                        mapped.pData.cast::<WaveformUniforms>(),
                        1,
                    );
                    context.Unmap(&cbuf, 0);
                }

                let vp = D3D11_VIEWPORT {
                    TopLeftX: 0.0,
                    TopLeftY: 0.0,
                    Width: w as f32,
                    Height: h as f32,
                    MinDepth: 0.0,
                    MaxDepth: 1.0,
                };
                context.RSSetViewports(Some(&[vp]));
                context.OMSetRenderTargets(Some(&[Some(target.clone())]), None);
                context.ClearRenderTargetView(target, &[0.032, 0.038, 0.050, 1.0]);
                context.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
                context.VSSetShader(&vs, None);
                context.PSSetShader(&ps, None);
                context.PSSetConstantBuffers(0, Some(&[Some(cbuf.clone())]));

                let srvs = [
                    cols_res.as_ref().map(|(_, s)| s.clone()),
                    beats_res.as_ref().map(|(_, s)| s.clone()),
                    anchors_res.as_ref().map(|(_, s)| s.clone()),
                    cues_res.as_ref().map(|(_, s)| s.clone()),
                ];
                context.PSSetShaderResources(0, Some(&srvs));
                context.Draw(3, 0);

                // SyncInterval = 1 locks to display VSync (60/120/144 Hz).
                let _ = swap_chain.Present(1, Default::default());
            }
            let present_ms = present_t0.elapsed().as_secs_f64() * 1000.0;

            if !is_overview {
                if is_playing {
                    if !was_playing {
                        play_frame_count = 0;
                    }
                    play_frame_count += 1;
                    if play_frame_count == 1 || play_frame_count % 120 == 0 {
                        write_diag_line(&format!(
                            "render[detail]: frame={} playhead={:.4}s wait={:.1}ms(rc={}) present={:.1}ms",
                            play_frame_count, playhead, wait_ms, wait_rc.0, present_ms
                        ));
                    }
                } else if was_playing {
                    write_diag_line(&format!(
                        "render[detail]: paused playhead={:.4}s wait={:.1}ms present={:.1}ms",
                        playhead, wait_ms, present_ms
                    ));
                }
            }
            was_playing = is_playing;
        }

        if !is_playing {
            // While paused, burn 0% CPU/GPU until a scrub, zoom, resize, or edit arrives.
            let rc = unsafe { WaitForSingleObject(wake_event.0, INFINITE) };
            if rc != WAIT_OBJECT_0 {
                break;
            }
        }
    }

    unsafe {
        let _ = CloseHandle(latency_waitable.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Graphics::Direct3D11::{
        D3D11_BIND_RENDER_TARGET, D3D11_CPU_ACCESS_READ, D3D11_MAP_READ, D3D11_USAGE_STAGING,
    };

    /// Render a single frame offscreen using D3D11 WARP with the exact production
    /// `VS_BYTECODE` / `PS_BYTECODE` / `WaveformUniforms` pipeline and return RGBA bytes.
    fn render_offscreen_rgba(
        is_overview: bool,
        w: u32,
        h: u32,
        scale: f32,
        playhead_sec: f64,
    ) -> Vec<u8> {
        let levels = [D3D_FEATURE_LEVEL_11_0];
        let mut device = None;
        let mut context = None;
        unsafe {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_WARP,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                Some(&levels),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
            .expect("WARP device");
        }
        let device = device.unwrap();
        let context = context.unwrap();

        let mut rt_tex = None;
        let rt_desc = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        unsafe {
            device
                .CreateTexture2D(&rt_desc, None, Some(&mut rt_tex))
                .unwrap()
        };
        let rt_tex = rt_tex.unwrap();
        let mut rtv = None;
        unsafe {
            device
                .CreateRenderTargetView(&rt_tex, None, Some(&mut rtv))
                .unwrap()
        };
        let rtv = rtv.unwrap();

        let mut vs = None;
        let mut ps = None;
        unsafe {
            device
                .CreateVertexShader(VS_BYTECODE, None, Some(&mut vs))
                .unwrap();
            device
                .CreatePixelShader(PS_BYTECODE, None, Some(&mut ps))
                .unwrap();
        }
        let vs = vs.unwrap();
        let ps = ps.unwrap();
        let cbuf = create_constant_buffer(&device).unwrap();

        let (rgb, fps, dur, beats, anchors, cues) = crate::generate_demo_waveform();
        let packed: Vec<u32> = rgb
            .chunks_exact(3)
            .map(|c| (c[0] as u32) | ((c[1] as u32) << 8) | ((c[2] as u32) << 16))
            .collect();
        let mut bar_num = 0u32;
        let beats_gpu: Vec<BeatGpu> = beats
            .iter()
            .map(|b| {
                if b.beat_number == 1 {
                    bar_num += 1;
                }
                BeatGpu {
                    time_sec: b.time_sec as f32,
                    beat_number: b.beat_number as u32,
                    bar_number: bar_num.max(1),
                    _pad: 0,
                }
            })
            .collect();
        let anchors_gpu: Vec<f32> = anchors.iter().map(|&a| a as f32).collect();
        let cues_gpu: Vec<CueGpu> = cues
            .iter()
            .map(|c| CueGpu {
                start_sec: (c.ms as f64 / 1000.0) as f32,
                end_sec: c.end_ms.map(|e| (e as f64 / 1000.0) as f32).unwrap_or(-1.0),
                kind: match c.kind {
                    1..=3 => c.kind as u32,
                    5..=9 => (c.kind - 1) as u32,
                    _ => 0,
                },
                _pad: 0,
            })
            .collect();

        let (_b0, s0) = create_structured_srv(&device, &packed).unwrap();
        let (_b1, s1) = create_structured_srv(&device, &beats_gpu).unwrap();
        let (_b2, s2) = create_structured_srv(&device, &anchors_gpu).unwrap();
        let (_b3, s3) = create_structured_srv(&device, &cues_gpu).unwrap();

        let width_pt = w as f64 / scale as f64;
        let visible_dur = width_pt / 95.0;
        let t_min = if is_overview {
            0.0
        } else {
            playhead_sec - visible_dur * 0.5
        };
        let t_max = if is_overview {
            dur
        } else {
            playhead_sec + visible_dur * 0.5
        };

        let uniforms = WaveformUniforms {
            viewport_width: w as f32,
            viewport_height: h as f32,
            top_rail_px: 15.0 * scale,
            backing_scale: scale,
            t_min: t_min as f32,
            t_max: t_max as f32,
            playhead_sec: playhead_sec as f32,
            duration_sec: dur as f32,
            visible_duration_sec: visible_dur as f32,
            waveform_fps: fps as f32,
            total_cols: packed.len() as u32,
            beat_count: beats_gpu.len() as u32,
            anchor_count: anchors_gpu.len() as u32,
            cue_count: cues_gpu.len() as u32,
            is_overview: if is_overview { 1 } else { 0 },
            temp_cue_sec: 7.5,
        };

        unsafe {
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            context
                .Map(&cbuf, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut mapped))
                .unwrap();
            std::ptr::copy_nonoverlapping(&uniforms, mapped.pData.cast::<WaveformUniforms>(), 1);
            context.Unmap(&cbuf, 0);

            let vp = D3D11_VIEWPORT {
                TopLeftX: 0.0,
                TopLeftY: 0.0,
                Width: w as f32,
                Height: h as f32,
                MinDepth: 0.0,
                MaxDepth: 1.0,
            };
            context.RSSetViewports(Some(&[vp]));
            context.OMSetRenderTargets(Some(&[Some(rtv.clone())]), None);
            context.ClearRenderTargetView(&rtv, &[0.032, 0.038, 0.050, 1.0]);
            context.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            context.VSSetShader(&vs, None);
            context.PSSetShader(&ps, None);
            context.PSSetConstantBuffers(0, Some(&[Some(cbuf)]));
            context.PSSetShaderResources(0, Some(&[Some(s0), Some(s1), Some(s2), Some(s3)]));
            context.Draw(3, 0);

            let staging_desc = D3D11_TEXTURE2D_DESC {
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                ..rt_desc
            };
            let mut staging = None;
            device
                .CreateTexture2D(&staging_desc, None, Some(&mut staging))
                .unwrap();
            let staging = staging.unwrap();
            context.CopyResource(&staging, &rt_tex);

            let mut read = D3D11_MAPPED_SUBRESOURCE::default();
            context
                .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut read))
                .unwrap();
            let mut rgba = vec![0u8; (w * h * 4) as usize];
            for y in 0..h as usize {
                let src = std::slice::from_raw_parts(
                    (read.pData as *const u8).add(y * read.RowPitch as usize),
                    (w * 4) as usize,
                );
                let dst = &mut rgba[y * (w * 4) as usize..(y + 1) * (w * 4) as usize];
                for x in 0..w as usize {
                    dst[x * 4] = src[x * 4 + 2];
                    dst[x * 4 + 1] = src[x * 4 + 1];
                    dst[x * 4 + 2] = src[x * 4];
                    dst[x * 4 + 3] = src[x * 4 + 3];
                }
            }
            context.Unmap(&staging, 0);
            rgba
        }
    }

    #[test]
    fn d3d11_waveform_shader_renders_non_blank_detail_and_overview() {
        let detail = render_offscreen_rgba(false, 1200, 184, 2.0, 15.0);
        let overview = render_offscreen_rgba(true, 1200, 60, 2.0, 15.0);

        // Verify substantial colorful waveform pixels exist (not blank clear color).
        let bright_detail = detail
            .chunks_exact(4)
            .filter(|px| px[0] > 80 || px[1] > 80 || px[2] > 80)
            .count();
        let bright_overview = overview
            .chunks_exact(4)
            .filter(|px| px[0] > 80 || px[1] > 80 || px[2] > 80)
            .count();
        assert!(
            bright_detail > 10_000,
            "detail waveform too dark: {bright_detail}"
        );
        assert!(
            bright_overview > 3_000,
            "overview waveform too dark: {bright_overview}"
        );

        if let Ok(dir) = std::env::var("REKORD_DUMP_WAVEFORM_DIR") {
            let p = std::path::PathBuf::from(dir);
            let _ = image::save_buffer(
                p.join("detail_warp.png"),
                &detail,
                1200,
                184,
                image::ColorType::Rgba8,
            );
            let _ = image::save_buffer(
                p.join("overview_warp.png"),
                &overview,
                1200,
                60,
                image::ColorType::Rgba8,
            );
        }
    }
}
