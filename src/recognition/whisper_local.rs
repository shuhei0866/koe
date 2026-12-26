use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use async_trait::async_trait;
use whisper_rs::{
    FullParams, SamplingStrategy, WhisperContext, WhisperContextParameters, WhisperState,
};

use crate::audio::AudioData;
use crate::config::WhisperLocalConfig;

use super::SpeechRecognizer;

/// VRAM that must still be free after the model is loaded before the whisper
/// state is allocated on the GPU. The state needs about 0.7 GB for large-v3
/// (KV caches plus compute buffers); the rest is margin for other processes.
///
/// When ggml fails to allocate a compute buffer on the GPU it dereferences a
/// null buffer instead of returning an error, so the whole daemon dies with
/// SIGSEGV. This check is the only point where Koe can still choose the CPU.
const GPU_STATE_HEADROOM_BYTES: usize = 1024 * 1024 * 1024;

pub struct WhisperLocalRecognizer {
    /// Allocated once at load time and reused for every transcription, so no
    /// GPU allocation happens while dictating. The mutex also serializes
    /// concurrent callers (hotkey dictation and meeting transcription share
    /// this recognizer), which keeps VRAM use at a single state.
    state: Arc<Mutex<WhisperState>>,
    language: String,
    prompt_hint: Mutex<String>,
    n_threads: i32,
    /// Live preview re-transcribes every few hundred milliseconds while
    /// recording. On the CPU each pass takes seconds, so the passes queue up
    /// behind the state mutex and delay the final transcript (measured: a
    /// 13.6 s utterance took 24 s). Only offer it on the GPU.
    on_gpu: bool,
}

impl WhisperLocalRecognizer {
    pub fn new(config: &WhisperLocalConfig) -> Result<Self> {
        let model_path = shellexpand::tilde(&config.model_path);
        let path = std::path::Path::new(model_path.as_ref());

        if !path.exists() {
            anyhow::bail!(
                "Whisper model not found: {}. Download from https://huggingface.co/ggerganov/whisper.cpp",
                path.display()
            );
        }
        let path_str = path
            .to_str()
            .ok_or_else(|| anyhow::anyhow!("model path is not valid UTF-8"))?;

        let load_on_cpu = || -> Result<WhisperContext> {
            let cpu_model = cpu_model_path(config).unwrap_or_else(|| path_str.to_string());
            tracing::info!("Loading whisper model on the CPU: {}", cpu_model);
            let mut cpu_params = WhisperContextParameters::default();
            cpu_params.use_gpu(false);
            WhisperContext::new_with_params(&cpu_model, cpu_params)
                .context("failed to load whisper model on the CPU")
        };

        let gpu_params = WhisperContextParameters::default();
        let (use_gpu, gpu_device) = (gpu_params.use_gpu, gpu_params.gpu_device);

        // Loading the model weights onto a GPU without room for them crashes
        // the same way, so check before loading too. The weights take about
        // the model file size in VRAM.
        if use_gpu {
            let model_bytes = usize::try_from(std::fs::metadata(path)?.len()).unwrap_or(usize::MAX);
            let needed = model_bytes.saturating_add(GPU_STATE_HEADROOM_BYTES);
            if let Some(free) = gpu_free_bytes(gpu_device) {
                if free < needed {
                    tracing::warn!(
                        "Only {} MiB of GPU memory is free (need {} MiB for {}); using the CPU instead. \
                         Another process (for example a local LLM) is probably using the GPU.",
                        free / (1024 * 1024),
                        needed / (1024 * 1024),
                        path.display(),
                    );
                    return Self::with_context(load_on_cpu()?, false, config);
                }
            }
        }

        tracing::info!("Loading whisper model: {}", path.display());
        let ctx = WhisperContext::new_with_params(path_str, gpu_params)
            .context("failed to load whisper model")?;

        let (ctx, on_gpu) = if use_gpu {
            match gpu_free_bytes(gpu_device) {
                Some(free) if free < GPU_STATE_HEADROOM_BYTES => {
                    tracing::warn!(
                        "Only {} MiB of GPU memory is free after loading the model \
                         (need {} MiB for transcription); using the CPU instead. \
                         Another process (for example a local LLM) is probably using the GPU.",
                        free / (1024 * 1024),
                        GPU_STATE_HEADROOM_BYTES / (1024 * 1024),
                    );
                    drop(ctx);
                    (load_on_cpu()?, false)
                }
                Some(free) => {
                    tracing::info!(
                        "GPU memory free after loading the model: {} MiB",
                        free / (1024 * 1024)
                    );
                    (ctx, true)
                }
                // No GPU backend (CPU-only build or no device): whisper uses the CPU.
                None => (ctx, false),
            }
        } else {
            (ctx, false)
        };

        Self::with_context(ctx, on_gpu, config)
    }

    fn with_context(
        ctx: WhisperContext,
        on_gpu: bool,
        config: &WhisperLocalConfig,
    ) -> Result<Self> {
        let state = ctx.create_state().context("creating whisper state")?;

        Ok(Self {
            state: Arc::new(Mutex::new(state)),
            language: config.language.clone(),
            prompt_hint: Mutex::new(String::new()),
            n_threads: physical_cores(),
            on_gpu,
        })
    }
}

/// The configured CPU fallback model, if it is set and exists.
fn cpu_model_path(config: &WhisperLocalConfig) -> Option<String> {
    let raw = config.cpu_model_path.as_deref()?.trim();
    if raw.is_empty() {
        return None;
    }
    let expanded = shellexpand::tilde(raw).into_owned();
    if std::path::Path::new(&expanded).exists() {
        Some(expanded)
    } else {
        tracing::warn!(
            "CPU fallback model not found: {}; using model_path on the CPU",
            expanded
        );
        None
    }
}

/// Number of physical CPU cores. Whisper runs fastest with one thread per
/// physical core; SMT siblings slow it down (measured on a Ryzen 7 9700X:
/// 8 threads 1.2 s, 16 threads 1.9 s, whisper-rs default 4 threads 1.9 s).
fn physical_cores() -> i32 {
    let logical = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4);
    let physical = std::fs::read_to_string("/proc/cpuinfo")
        .ok()
        .map(|info| count_physical_cores(&info))
        .filter(|&n| n > 0)
        .unwrap_or(logical);
    i32::try_from(physical.min(logical)).unwrap_or(4)
}

/// Count distinct (physical id, core id) pairs in /proc/cpuinfo.
fn count_physical_cores(cpuinfo: &str) -> usize {
    let mut cores = std::collections::HashSet::new();
    for block in cpuinfo.split("\n\n") {
        let field = |name: &str| {
            block.lines().find_map(|line| {
                let (key, value) = line.split_once(':')?;
                (key.trim() == name).then(|| value.trim().to_string())
            })
        };
        if let Some(core) = field("core id") {
            cores.insert((field("physical id").unwrap_or_default(), core));
        }
    }
    cores.len()
}

/// The GPU whisper.cpp would use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GpuInfo {
    pub free_bytes: usize,
    /// Built into the CPU; shares the main memory and is much slower.
    #[cfg_attr(not(feature = "gui"), allow(dead_code))]
    pub integrated: bool,
}

impl GpuInfo {
    /// Whether whisper would run a model of this file size on the GPU.
    #[cfg(feature = "gui")]
    pub fn fits(&self, model_bytes: u64) -> bool {
        self.free_bytes as u64 >= model_bytes.saturating_add(GPU_STATE_HEADROOM_BYTES as u64)
    }
}

/// The GPU used with the default parameters, or `None` without a usable one.
/// Starts the GPU backend on the first call, so keep it off the UI thread.
#[cfg(feature = "gui")]
pub fn default_gpu() -> Option<GpuInfo> {
    gpu_info(WhisperContextParameters::default().gpu_device)
}

fn gpu_free_bytes(gpu_device: i32) -> Option<usize> {
    gpu_info(gpu_device).map(|gpu| gpu.free_bytes)
}

/// The GPU whisper.cpp picks for `gpu_device`, using the same selection rule
/// as `whisper_backend_init_gpu` (count GPU and iGPU devices).
fn gpu_info(gpu_device: i32) -> Option<GpuInfo> {
    use whisper_rs_sys::{
        ggml_backend_dev_count, ggml_backend_dev_get, ggml_backend_dev_memory,
        ggml_backend_dev_type, ggml_backend_dev_type_GGML_BACKEND_DEVICE_TYPE_GPU as GPU,
        ggml_backend_dev_type_GGML_BACKEND_DEVICE_TYPE_IGPU as IGPU,
    };

    let target = usize::try_from(gpu_device).ok()?;
    let mut seen = 0usize;
    // SAFETY: ggml creates its device registry on first use, and these calls
    // only read device properties.
    unsafe {
        for i in 0..ggml_backend_dev_count() {
            let dev = ggml_backend_dev_get(i);
            if dev.is_null() {
                continue;
            }
            let kind = ggml_backend_dev_type(dev);
            if kind != GPU && kind != IGPU {
                continue;
            }
            if seen == target {
                let (mut free, mut total) = (0usize, 0usize);
                ggml_backend_dev_memory(dev, &mut free, &mut total);
                return Some(GpuInfo {
                    free_bytes: free,
                    integrated: kind == IGPU,
                });
            }
            seen += 1;
        }
    }
    None
}

#[async_trait]
impl SpeechRecognizer for WhisperLocalRecognizer {
    fn set_prompt_hint(&self, hint: &str) {
        if let Ok(mut h) = self.prompt_hint.lock() {
            *h = hint.to_string();
        }
    }

    fn supports_live(&self) -> bool {
        self.on_gpu
    }

    async fn transcribe(&self, audio: &AudioData) -> Result<String> {
        let samples = audio.resample_to_16khz();

        if samples.is_empty() {
            return Ok(String::new());
        }

        let language = self.language.clone();
        let prompt_hint = self
            .prompt_hint
            .lock()
            .map(|h| h.clone())
            .unwrap_or_default();

        // whisper-rs is blocking, so run in a blocking thread.
        // The blocking task holds its own reference, so the state stays
        // alive even if this recognizer is dropped (config reload, shutdown).
        let state = Arc::clone(&self.state);
        let n_threads = self.n_threads;
        let result = tokio::task::spawn_blocking(move || -> Result<String> {
            let mut state = state
                .lock()
                .map_err(|_| anyhow::anyhow!("whisper state lock poisoned"))?;
            let mut params = FullParams::new(SamplingStrategy::Greedy { best_of: 1 });

            params.set_language(Some(&language));
            params.set_n_threads(n_threads);
            params.set_print_special(false);
            params.set_print_progress(false);
            params.set_print_realtime(false);
            params.set_print_timestamps(false);
            params.set_suppress_blank(true);
            params.set_suppress_nst(true);
            // The state is reused, so drop the text decoded by the previous
            // call; otherwise it would leak into this utterance as context.
            params.set_no_context(true);

            if !prompt_hint.is_empty() {
                params.set_initial_prompt(&prompt_hint);
            }

            state
                .full(params, &samples)
                .map_err(|e| anyhow::anyhow!("whisper transcription failed: {}", e))?;

            let num_segments = state.full_n_segments();
            let mut text = String::new();
            for i in 0..num_segments {
                if let Some(segment) = state.get_segment(i) {
                    if let Ok(s) = segment.to_str() {
                        text.push_str(s);
                    }
                }
            }

            Ok(text.trim().to_string())
        })
        .await
        .context("whisper task panicked")??;

        tracing::debug!("Whisper transcription: {}", result);
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_physical_cores_not_smt_siblings() {
        // Two logical CPUs share core 0, one more is core 1.
        let info = "processor\t: 0\nphysical id\t: 0\ncore id\t: 0\n\n\
                    processor\t: 1\nphysical id\t: 0\ncore id\t: 1\n\n\
                    processor\t: 2\nphysical id\t: 0\ncore id\t: 0\n";
        assert_eq!(count_physical_cores(info), 2);
        assert_eq!(count_physical_cores("processor\t: 0\n"), 0);
    }

    #[test]
    fn missing_or_empty_cpu_model_falls_back_to_model_path() {
        let mut config = WhisperLocalConfig {
            model_path: "/models/large.bin".into(),
            language: "ja".into(),
            cpu_model_path: None,
        };
        assert_eq!(cpu_model_path(&config), None);
        config.cpu_model_path = Some("  ".into());
        assert_eq!(cpu_model_path(&config), None);
        config.cpu_model_path = Some("/nonexistent/koe-test-model.bin".into());
        assert_eq!(cpu_model_path(&config), None);
        let existing = std::env::current_exe().unwrap();
        config.cpu_model_path = Some(existing.to_string_lossy().into_owned());
        assert_eq!(
            cpu_model_path(&config),
            Some(existing.to_string_lossy().into_owned())
        );
    }

    /// Runs against a real model:
    /// `KOE_WHISPER_TEST_MODEL=~/.local/share/koe/models/ggml-large-v3.bin
    ///  cargo test --release reused_state -- --ignored --nocapture`
    #[tokio::test]
    #[ignore = "needs a whisper model; set KOE_WHISPER_TEST_MODEL"]
    async fn reused_state_transcribes_repeatedly_and_concurrently() {
        let Ok(model_path) = std::env::var("KOE_WHISPER_TEST_MODEL") else {
            eprintln!("KOE_WHISPER_TEST_MODEL not set; skipping");
            return;
        };
        let recognizer = Arc::new(
            WhisperLocalRecognizer::new(&WhisperLocalConfig {
                model_path,
                language: "ja".into(),
                cpu_model_path: None,
            })
            .unwrap(),
        );
        let audio = AudioData {
            sample_rate: 16_000,
            samples: (0..16_000 * 2)
                .map(|i| 0.05 * (i as f32 * 440.0 * std::f32::consts::TAU / 16_000.0).sin())
                .collect(),
        };

        for _ in 0..3 {
            recognizer.transcribe(&audio).await.unwrap();
        }
        // Hotkey dictation and meeting transcription can call at the same time.
        let (a, b) = tokio::join!(recognizer.transcribe(&audio), recognizer.transcribe(&audio));
        a.unwrap();
        b.unwrap();
    }
}
