//! PhaseIt v1.0 ONNX model cache/downloader and inference session (`ort`).

use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use anyhow::{Context, Result, anyhow, bail};
use ort::environment::Environment;
use ort::session::Session;
use ort::session::builder::GraphOptimizationLevel;
use ort::value::TensorRef;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::paths;
use crate::phaseit::audio::{self, N_MELS};
use crate::phaseit::decoder::{DecodeMode, DecodedGrid, PhaseItHeads, decode_phaseit_grid};

pub const MODEL_VERSION: &str = "v1.0.0";
pub const MODEL_FILENAME: &str = "phaseit-v1.0.0.onnx";
pub const MODEL_URL: &str = "https://huggingface.co/alluja/PhaseIt/resolve/v1.0.0/phaseit.onnx";
pub const MODEL_SHA256: &str = "44b297ffa865ef5661f5e85511294cd00c5cf55909472776e662886c33c6782e";

/// Resolve a configured CPU thread/core budget (`0` = auto / half available cores).
pub fn resolve_threads(configured: usize) -> usize {
    let max_cores = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4);
    if configured == 0 {
        crate::compat::default_jobs().clamp(1, max_cores)
    } else {
        configured.clamp(1, max_cores)
    }
}

/// Split a total CPU core budget into `(parallel_workers, intra_threads_per_worker)`
/// for a batch of `track_count` tracks so total CPU usage stays bounded.
pub fn batch_thread_split(budget: usize, track_count: usize) -> (usize, usize) {
    let budget = budget.max(1);
    if track_count <= 1 || budget <= 1 {
        return (1, budget);
    }
    let workers = (budget / 2).clamp(1, track_count.min(4));
    let intra = (budget / workers).max(1);
    (workers, intra)
}

/// Cache status of the PhaseIt ONNX model weights for Settings UI reporting.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelStatus {
    pub path: PathBuf,
    pub cached: bool,
    pub size_bytes: u64,
    pub version: String,
}

/// Inspect whether the PhaseIt ONNX model is already present on disk.
pub fn model_status(explicit: Option<&Path>) -> Result<ModelStatus> {
    let path = match explicit {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        _ => default_model_path()?,
    };
    let (cached, size_bytes) = match fs::metadata(&path) {
        Ok(m) if m.len() > 1_000_000 => (true, m.len()),
        _ => (false, 0),
    };
    Ok(ModelStatus {
        path,
        cached,
        size_bytes,
        version: MODEL_VERSION.to_string(),
    })
}

static ORT_ENV: OnceLock<std::result::Result<Environment, String>> = OnceLock::new();

fn ort_environment() -> Result<&'static Environment> {
    let res = ORT_ENV.get_or_init(|| {
        ort::init()
            .with_name("rekord-ripper-phaseit")
            .build()
            .map_err(|e| e.to_string())
    });
    match res {
        Ok(env) => Ok(env),
        Err(msg) => bail!("failed to initialize ONNX Runtime environment: {msg}"),
    }
}

/// Default local cache path for the PhaseIt v1.0 ONNX model.
pub fn default_model_path() -> Result<PathBuf> {
    Ok(paths::data_dir()?.join("models").join(MODEL_FILENAME))
}

/// Return a ready-to-load PhaseIt ONNX model path.
///
/// If `explicit` is given, verifies it exists and returns it directly.
/// Otherwise downloads `phaseit-v1.0.0.onnx` from HuggingFace into the local
/// cache on first use and verifies its SHA-256 digest.
pub fn ensure_model(explicit: Option<&Path>) -> Result<PathBuf> {
    ensure_model_with_progress(explicit, |_, _| {})
}

/// Same as [`ensure_model`], reporting `(downloaded_bytes, total_bytes)` while
/// downloading so GUI frontends can surface live progress.
pub fn ensure_model_with_progress<F: FnMut(u64, Option<u64>)>(
    explicit: Option<&Path>,
    mut on_progress: F,
) -> Result<PathBuf> {
    if let Some(p) = explicit
        && !p.as_os_str().is_empty()
    {
        if !p.exists() {
            bail!("PhaseIt model not found at {}", p.display());
        }
        return Ok(p.to_path_buf());
    }

    let cached = default_model_path()?;
    if cached.exists() {
        let meta = fs::metadata(&cached)
            .with_context(|| format!("stat cached model {}", cached.display()))?;
        if meta.len() > 1_000_000 {
            return Ok(cached);
        }
    }

    download_model(&cached, &mut on_progress)?;
    Ok(cached)
}

fn download_model<F: FnMut(u64, Option<u64>)>(dst: &Path, on_progress: &mut F) -> Result<()> {
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    }
    eprintln!("downloading PhaseIt {MODEL_VERSION} model from {MODEL_URL} ...");

    let agent = ureq::Agent::new_with_defaults();
    let mut resp = agent
        .get(MODEL_URL)
        .call()
        .with_context(|| format!("GET {MODEL_URL}"))?;

    let total_bytes: Option<u64> = resp
        .headers()
        .get("content-length")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<u64>().ok());

    let tmp = dst.with_file_name(format!(".{MODEL_FILENAME}.{}.part", std::process::id()));
    let mut out = File::create(&tmp).with_context(|| format!("create {}", tmp.display()))?;
    let mut reader = resp.body_mut().as_reader();
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    let mut written = 0u64;
    let mut last_pct = 999u64;

    loop {
        let n = reader
            .read(&mut buf)
            .context("read model download stream")?;
        if n == 0 {
            break;
        }
        out.write_all(&buf[..n])
            .with_context(|| format!("write {}", tmp.display()))?;
        hasher.update(&buf[..n]);
        written += n as u64;
        on_progress(written, total_bytes);
        if let Some(total) = total_bytes
            && total > 0
        {
            let pct = (written * 100) / total;
            if pct != last_pct && (pct.is_multiple_of(10) || pct == 100) {
                eprint!(
                    "\r  {:.1} / {:.1} MB ({pct}%)",
                    written as f64 / (1024.0 * 1024.0),
                    total as f64 / (1024.0 * 1024.0)
                );
                let _ = std::io::stderr().flush();
                last_pct = pct;
            }
        }
    }
    if total_bytes.is_some() {
        eprintln!();
    }
    out.sync_all().context("sync downloaded model")?;
    drop(out);

    let digest = format!("{:x}", hasher.finalize());
    if digest != MODEL_SHA256 {
        let _ = fs::remove_file(&tmp);
        bail!(
            "downloaded PhaseIt model SHA-256 mismatch:\n  expected: {MODEL_SHA256}\n  actual:   {digest}"
        );
    }

    fs::rename(&tmp, dst).with_context(|| {
        let _ = fs::remove_file(&tmp);
        format!("rename {} -> {}", tmp.display(), dst.display())
    })?;
    eprintln!("cached PhaseIt {MODEL_VERSION} at {}", dst.display());
    Ok(())
}

/// Complete analysis output for a single audio file.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AnalysisOutput {
    pub duration_sec: f64,
    pub n_frames: usize,
    pub grid: DecodedGrid,
}

/// Loaded PhaseIt ONNX Runtime inference engine.
pub struct PhaseItEngine {
    session: Session,
}

impl PhaseItEngine {
    /// Load a PhaseIt ONNX model from disk using the default auto core budget.
    pub fn load(model_path: &Path, use_coreml: bool) -> Result<Self> {
        Self::load_with_threads(model_path, use_coreml, resolve_threads(0))
    }

    /// Load a PhaseIt ONNX model with an explicit ONNX Runtime intra-op thread count.
    pub fn load_with_threads(
        model_path: &Path,
        use_coreml: bool,
        intra_threads: usize,
    ) -> Result<Self> {
        let env = ort_environment()?;
        let threads = intra_threads.max(1);
        let mut builder = Session::builder(env)
            .map_err(|e| anyhow!("ort Session::builder: {e}"))?
            .with_optimization_level(GraphOptimizationLevel::Level3)
            .map_err(|e| anyhow!("ort optimization level: {e}"))?
            .with_intra_threads(threads)
            .map_err(|e| anyhow!("ort intra threads: {e}"))?
            .with_inter_threads(1)
            .map_err(|e| anyhow!("ort inter threads: {e}"))?;

        #[cfg(target_os = "macos")]
        if use_coreml {
            let coreml = ort::ep::CoreML::default()
                .with_model_format(ort::ep::coreml::ModelFormat::MLProgram)
                .build();
            builder = builder
                .with_execution_providers([coreml])
                .map_err(|e| anyhow!("register CoreML EP: {e}"))?;
        }
        #[cfg(not(target_os = "macos"))]
        let _ = use_coreml;

        let session = builder
            .commit_from_file(model_path)
            .map_err(|e| anyhow!("load ONNX model {}: {e}", model_path.display()))?;
        Ok(Self { session })
    }

    /// Decode an audio file, extract dual-resolution mel features, run PhaseIt,
    /// and decode the final beat grid.
    pub fn analyze_file(&mut self, audio_path: &Path, mode: DecodeMode) -> Result<AnalysisOutput> {
        let mel = audio::extract_multires_mel(audio_path)?;
        self.analyze_mel(&mel, mode)
    }

    /// Run PhaseIt inference + decoding from already-decoded 22,050 Hz mono PCM
    /// so callers can compute ANLZ waveforms and loudness without decoding twice.
    pub fn analyze_mono(&mut self, mono: &[f32], mode: DecodeMode) -> Result<AnalysisOutput> {
        let mel = audio::extract_multires_mel_from_mono(mono);
        self.analyze_mel(&mel, mode)
    }

    /// Run PhaseIt inference + decoding on an already-extracted spectrogram.
    pub fn analyze_mel(
        &mut self,
        mel: &audio::MelSpectrogram,
        mode: DecodeMode,
    ) -> Result<AnalysisOutput> {
        let t_len = mel.n_frames;
        let input = TensorRef::from_array_view(([1usize, 2, N_MELS, t_len], mel.data.as_slice()))
            .map_err(|e| anyhow!("create mel input tensor: {e}"))?;

        let outputs = self
            .session
            .run(ort::inputs!["mel" => input])
            .map_err(|e| anyhow!("PhaseIt ONNX inference failed: {e}"))?;

        let extract_f32 = |name: &str| -> Result<Vec<f32>> {
            let val = outputs
                .get(name)
                .ok_or_else(|| anyhow!("ONNX output `{name}` missing"))?;
            let (_shape, slice) = val
                .try_extract_tensor::<f32>()
                .map_err(|e| anyhow!("extract `{name}` tensor: {e}"))?;
            Ok(slice.to_vec())
        };

        let phase_beat = extract_f32("phase_beat")?;
        let phase_bar = extract_f32("phase_bar")?;
        let phase_phrase = extract_f32("phase_phrase")?;
        let log_tempo = extract_f32("log_tempo")?;
        let anchor_logit = extract_f32("anchor_logit")?;
        let elasticity_logit = extract_f32("elasticity_logit")?;
        let beat_logit = extract_f32("beat_logit")?;
        let downbeat_logit = extract_f32("downbeat_logit")?;
        let meter_logit = extract_f32("meter_logit")?;

        let anchor_prob = sigmoid_vec(&anchor_logit);
        let elasticity = sigmoid_vec(&elasticity_logit);
        let beat_prob = sigmoid_vec(&beat_logit);
        let downbeat_prob = sigmoid_vec(&downbeat_logit);
        let meter_prob = softmax_channels(&meter_logit, 7, t_len);

        let heads = PhaseItHeads {
            phase_beat: &phase_beat,
            phase_bar: &phase_bar,
            phase_phrase: &phase_phrase,
            log_tempo: &log_tempo,
            anchor_prob: &anchor_prob,
            elasticity: &elasticity,
            beat_prob: Some(&beat_prob),
            downbeat_prob: Some(&downbeat_prob),
            meter_prob: Some(&meter_prob),
            n_frames: t_len,
        };

        let grid = decode_phaseit_grid(&heads, mode);
        Ok(AnalysisOutput {
            duration_sec: mel.duration_sec,
            n_frames: t_len,
            grid,
        })
    }
}

#[inline]
fn sigmoid_f32(x: f32) -> f32 {
    if x >= 0.0 {
        1.0 / (1.0 + (-x).exp())
    } else {
        let e = x.exp();
        e / (1.0 + e)
    }
}

fn sigmoid_vec(logits: &[f32]) -> Vec<f32> {
    logits.iter().map(|&x| sigmoid_f32(x)).collect()
}

/// Softmax over `n_classes` along axis 0 of a flat `(n_classes, t_len)` tensor.
fn softmax_channels(logits: &[f32], n_classes: usize, t_len: usize) -> Vec<f32> {
    if logits.len() < n_classes * t_len || t_len == 0 {
        return Vec::new();
    }
    let mut probs = vec![0.0f32; n_classes * t_len];
    for t in 0..t_len {
        let mut max_v = f32::NEG_INFINITY;
        for c in 0..n_classes {
            let v = logits[c * t_len + t];
            if v > max_v {
                max_v = v;
            }
        }
        let mut sum = 0.0f32;
        for c in 0..n_classes {
            let e = (logits[c * t_len + t] - max_v).exp();
            probs[c * t_len + t] = e;
            sum += e;
        }
        let inv = 1.0 / sum.max(1e-12);
        for c in 0..n_classes {
            probs[c * t_len + t] *= inv;
        }
    }
    probs
}
