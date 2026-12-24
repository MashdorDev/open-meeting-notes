// High-level client API for built-in AI summary generation
// Provides simple interface for generating text using the sidecar

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use once_cell::sync::Lazy;
use serde::{Deserialize, Serialize};
use std::sync::RwLock;
use tokio::sync::{Mutex, MutexGuard};
use tokio_util::sync::CancellationToken;

use super::models;
use super::sidecar::SidecarManager;

// ============================================================================
// Request/Response Types
// ============================================================================

#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Request {
    Generate {
        prompt: String,
        max_tokens: Option<i32>,
        context_size: Option<u32>,
        model_path: Option<String>,
        // Sampling parameters
        temperature: Option<f32>,
        top_k: Option<i32>,
        top_p: Option<f32>,
        presence_penalty: Option<f32>,
        frequency_penalty: Option<f32>,
        repeat_penalty: Option<f32>,
        penalty_last_n: Option<i32>,
        stop_tokens: Option<Vec<String>>,
    },
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Response {
    Response { text: String, error: Option<String> },
    Error { message: String },
    Pong { gpu: Option<bool> },
}

// ============================================================================
// Global Sidecar Manager
// ============================================================================

lazy_static::lazy_static! {
    static ref SIDECAR_MANAGER: Arc<Mutex<Option<Arc<SidecarManager>>>> = Arc::new(Mutex::new(None));
}

// Model path cache to avoid repeated filesystem I/O and model lookups
static MODEL_PATH_CACHE: Lazy<RwLock<HashMap<String, PathBuf>>> = Lazy::new(|| {
    RwLock::new(HashMap::new())
});

/// Initialize the global sidecar manager
pub async fn init_sidecar_manager(app_data_dir: PathBuf) -> Result<()> {
    let manager = SidecarManager::new(app_data_dir)?;
    let mut global_manager = SIDECAR_MANAGER.lock().await;
    *global_manager = Some(Arc::new(manager));
    Ok(())
}

/// Get the global sidecar manager
async fn get_sidecar_manager() -> Result<Arc<SidecarManager>> {
    let global_manager = SIDECAR_MANAGER.lock().await;
    global_manager
        .clone()
        .ok_or_else(|| anyhow!("Sidecar manager not initialized. Call init_sidecar_manager first."))
}

async fn get_or_init_sidecar_manager(app_data_dir: &PathBuf) -> Result<Arc<SidecarManager>> {
    let mut global_manager = SIDECAR_MANAGER.lock().await;
    if let Some(manager) = global_manager.as_ref() {
        return Ok(manager.clone());
    }
    log::info!("Initializing sidecar manager");
    let manager = Arc::new(SidecarManager::new(app_data_dir.clone())?);
    *global_manager = Some(manager.clone());
    Ok(manager)
}

/// One request at a time: a cancelled one keeps its turn until its sidecar
/// has stopped, and a model change never interrupts a running summary
async fn take_turn<'a>(
    manager: &'a SidecarManager,
    cancellation_token: Option<&CancellationToken>,
) -> Result<MutexGuard<'a, ()>> {
    match cancellation_token {
        Some(token) => tokio::select! {
            turn = manager.wait_for_turn() => Ok(turn),
            _ = token.cancelled() => {
                Err(anyhow!("Generation cancelled while waiting for the sidecar"))
            }
        },
        None => Ok(manager.wait_for_turn().await),
    }
}

/// Get cached model path with read-through caching to avoid repeated filesystem I/O
fn get_cached_model_path(app_data_dir: &PathBuf, model_name: &str) -> Result<PathBuf> {
    // Try read lock first (fast path for cache hits)
    {
        let cache = MODEL_PATH_CACHE.read().unwrap();
        if let Some(path) = cache.get(model_name) {
            // Verify file still exists before returning cached path
            if path.exists() {
                return Ok(path.clone());
            }
        }
    }

    // Cache miss or file deleted - acquire write lock and update cache
    let mut cache = MODEL_PATH_CACHE.write().unwrap();

    // Double-check after acquiring write lock (another thread may have updated it)
    if let Some(path) = cache.get(model_name) {
        if path.exists() {
            return Ok(path.clone());
        }
    }

    // Resolve model path (involves model lookup + filesystem operations)
    let model_path = models::get_model_path(app_data_dir, model_name)?;

    if !model_path.exists() {
        return Err(anyhow!(
            "Model file not found: {}. Please download the model '{}' first.",
            model_path.display(),
            model_name
        ));
    }

    // Cache the validated path
    cache.insert(model_name.to_string(), model_path.clone());
    Ok(model_path)
}

// ============================================================================
// Public API
// ============================================================================

/// Generate text using built-in AI
///
/// # Arguments
/// * `app_data_dir` - Application data directory (for model resolution)
/// * `model_name` - Model name (e.g., "gemma3:1b")
/// * `system_prompt` - System instructions for the model
/// * `user_prompt` - User message/task
/// * `cancellation_token` - Optional token for cancellation
///
/// # Returns
/// Generated text
pub async fn generate_with_builtin(
    app_data_dir: &PathBuf,
    model_name: &str,
    system_prompt: &str,
    user_prompt: &str,
    cancellation_token: Option<&CancellationToken>,
) -> Result<String> {
    // Check cancellation at start
    if let Some(token) = cancellation_token {
        if token.is_cancelled() {
            return Err(anyhow!("Generation cancelled before starting"));
        }
    }

    log::info!("Built-in AI generation request");
    log::info!("Model: {}", model_name);

    // Get model definition
    let model_def = models::get_model_by_name(model_name)
        .ok_or_else(|| anyhow!("Unknown model: {}", model_name))?;

    // Resolve model path with caching (avoids repeated filesystem I/O)
    let model_path = get_cached_model_path(app_data_dir, model_name)?;

    // Apply model-specific chat template
    let formatted_prompt =
        models::format_prompt(&model_def.template, system_prompt, user_prompt)?;
    let manager = get_or_init_sidecar_manager(app_data_dir).await?;
    let _turn = take_turn(&manager, cancellation_token).await?;

    // Ensure sidecar is running with this model
    manager.ensure_running(model_path.clone()).await?;

    // Check cancellation after sidecar startup
    if let Some(token) = cancellation_token {
        if token.is_cancelled() {
            return Err(anyhow!("Generation cancelled during sidecar startup"));
        }
    }

    // Prepare generation request with model-specific sampling parameters
    let sampling = model_def.sampling.sanitize_for_llama_helper();
    let request = Request::Generate {
        prompt: formatted_prompt,
        max_tokens: Some(models::DEFAULT_MAX_TOKENS),
        context_size: Some(model_def.context_size),
        model_path: Some(model_path.to_string_lossy().to_string()),
        temperature: Some(sampling.temperature),
        top_k: Some(sampling.top_k),
        top_p: Some(sampling.top_p),
        presence_penalty: Some(sampling.presence_penalty),
        frequency_penalty: Some(sampling.frequency_penalty),
        repeat_penalty: Some(sampling.repeat_penalty),
        penalty_last_n: Some(sampling.penalty_last_n),
        stop_tokens: Some(sampling.stop_tokens),
    };

    let request_json = serde_json::to_string(&request)?;

    // Send request with timeout
    let timeout = Duration::from_secs(models::GENERATION_TIMEOUT_SECS);

    log::info!("Sending generation request to sidecar");

    let response_json = send_or_cancel(&manager, request_json, timeout, cancellation_token).await?;

    // Check cancellation before parsing response
    if let Some(token) = cancellation_token {
        if token.is_cancelled() {
            return Err(anyhow!("Generation cancelled"));
        }
    }

    // Parse response
    let response: Response = serde_json::from_str(&response_json)
        .with_context(|| format!("Failed to parse response: {}", response_json))?;

    match response {
        Response::Response { text, error } => {
            if let Some(err_msg) = error {
                Err(anyhow!("Generation failed: {}", err_msg))
            } else {
                log::info!("Generation completed: {} chars", text.len());
                Ok(text)
            }
        }
        Response::Error { message } => Err(anyhow!("Sidecar error: {}", message)),
        Response::Pong { .. } => Err(anyhow!("Unexpected sidecar response: {}", response_json)),
    }
}

/// Sends a request. A cancel stops the helper, which ends its work at once.
async fn send_or_cancel(
    manager: &SidecarManager,
    request_json: String,
    timeout: Duration,
    cancellation_token: Option<&CancellationToken>,
) -> Result<String> {
    let Some(token) = cancellation_token else {
        return manager.send_request(request_json, timeout).await;
    };
    tokio::select! {
        result = manager.send_request(request_json, timeout) => result,
        _ = token.cancelled() => {
            log::warn!("Generation cancelled by user, shutting down sidecar");
            if let Err(e) = manager.shutdown().await {
                log::error!("Failed to shutdown sidecar during cancellation: {}", e);
            }
            Err(anyhow!("Generation cancelled by user"))
        }
    }
}

/// Whether the helper runs this model on a GPU. Loads the model to find out:
/// that depends on the GPU memory that is free at that moment.
pub async fn helper_has_gpu(
    app_data_dir: &PathBuf,
    model_name: &str,
    cancellation_token: Option<&CancellationToken>,
) -> Result<bool> {
    let model_def =
        models::get_model_by_name(model_name).ok_or_else(|| anyhow!("Unknown model: {}", model_name))?;
    let model_path = get_cached_model_path(app_data_dir, model_name)?;
    let manager = get_or_init_sidecar_manager(app_data_dir).await?;
    let _turn = take_turn(&manager, cancellation_token).await?;
    manager.ensure_running(model_path.clone()).await?;
    let request = serde_json::json!({
        "type": "ping",
        "model_path": model_path,
        "context_size": model_def.context_size,
    });
    let timeout = Duration::from_secs(120);
    let response = send_or_cancel(&manager, request.to_string(), timeout, cancellation_token).await?;
    match serde_json::from_str(&response)? {
        Response::Pong { gpu: Some(gpu) } => Ok(gpu),
        _ => Err(anyhow!("The helper did not name its device: {}", response)),
    }
}

/// Shutdown the global sidecar in the background once the running request is done
pub async fn shutdown_sidecar_gracefully() -> Result<()> {
    let manager_opt = SIDECAR_MANAGER.lock().await.clone();

    if let Some(manager) = manager_opt {
        tokio::spawn(async move {
            let _turn = manager.wait_for_turn().await;
            if let Err(e) = manager.shutdown().await {
                log::error!("Error during graceful shutdown: {}", e);
            }
        });
    }

    Ok(())
}

/// Force shutdown the global sidecar (for app exit)
/// Directly kills the process without waiting for active requests to complete.
/// This is synchronous and blocks until the sidecar is terminated.
pub async fn force_shutdown_sidecar() -> Result<()> {
    SidecarManager::refuse_new_sidecars();

    let manager_opt = {
        let mut global_manager = SIDECAR_MANAGER.lock().await;
        global_manager.take()
    };

    if let Some(manager) = manager_opt {
        log::info!("Force shutting down sidecar for app exit");
        // Sends the shutdown command and force kills after 3s
        manager.shutdown().await?;
    }

    Ok(())
}

/// Check if sidecar is healthy
pub async fn is_sidecar_healthy() -> bool {
    if let Ok(manager) = get_sidecar_manager().await {
        manager.is_healthy()
    } else {
        false
    }
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    /// A helper that answers every line, unless a `busy` file lies next to it:
    /// then it deletes the file and reads nothing more until it gets killed.
    #[cfg(windows)]
    const FAKE_HELPER: &str = r#"@echo off
:next
set /p request= || exit
if exist "%~dp0busy" (
  del "%~dp0busy"
  for /l %%i in (1,0,2) do rem
)
echo {"type":"response","text":"done","error":null}
goto next
"#;

    #[cfg(windows)]
    #[tokio::test]
    async fn a_summary_waits_for_the_helper_of_a_cancelled_one() {
        let dir = tempfile::tempdir().unwrap();
        let app_data = dir.path().to_path_buf();
        let model = models::get_model_path(&app_data, "qwen3.5:2b").unwrap();
        std::fs::create_dir_all(model.parent().unwrap()).unwrap();
        std::fs::write(&model, "").unwrap();
        let busy = dir.path().join("busy");
        std::fs::write(&busy, "").unwrap();
        let helper = dir.path().join("helper.cmd");
        std::fs::write(&helper, FAKE_HELPER.replace('\n', "\r\n")).unwrap();
        std::env::set_var("OMN_LLAMA_HELPER", &helper);

        let summary = |prompt: String, token: CancellationToken| {
            let app_data = app_data.clone();
            tokio::spawn(async move {
                generate_with_builtin(&app_data, "qwen3.5:2b", "", &prompt, Some(&token)).await
            })
        };
        let cancelled = CancellationToken::new();
        // Longer than the pipe holds, so its write is still blocked at the cancel
        let first = summary("x".repeat(500_000), cancelled.clone());
        while busy.exists() {
            assert!(!first.is_finished(), "{:?}", first.await);
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        // One is queued before the cancel, one starts after it and is cancelled too
        let queued = summary(String::new(), CancellationToken::new());
        tokio::time::sleep(Duration::from_millis(100)).await;
        cancelled.cancel();
        let waiting = CancellationToken::new();
        let given_up = summary(String::new(), waiting.clone());
        tokio::time::sleep(Duration::from_millis(100)).await;
        waiting.cancel();

        let given_up = tokio::time::timeout(Duration::from_secs(1), given_up).await;
        assert!(given_up.expect("a waiting summary can be cancelled at once").unwrap().is_err());
        let first = tokio::time::timeout(Duration::from_secs(10), first).await;
        assert!(first.expect("a cancel stops a helper that reads nothing").unwrap().is_err());
        let queued = tokio::time::timeout(Duration::from_secs(60), queued).await;
        assert_eq!(queued.expect("no deadlock").unwrap().unwrap(), "done");
    }

    #[test]
    fn a_pong_names_the_device_except_from_an_old_helper() {
        let gpu = |json| match serde_json::from_str(json).unwrap() {
            Response::Pong { gpu } => gpu,
            other => panic!("{other:?}"),
        };
        assert_eq!(gpu(r#"{"type":"pong","gpu":false}"#), Some(false));
        assert_eq!(gpu(r#"{"type":"pong"}"#), None);
    }

    /// Reads nothing until it gets killed
    #[cfg(windows)]
    #[tokio::test]
    async fn the_time_limit_covers_a_prompt_that_nobody_reads() {
        let dir = tempfile::tempdir().unwrap();
        let helper = dir.path().join("helper.cmd");
        std::fs::write(&helper, "@for /l %%i in (1,0,2) do @rem\r\n").unwrap();
        let manager = SidecarManager::with_helper(helper);
        manager.ensure_running(dir.path().join("model")).await.unwrap();

        // Longer than the pipe holds
        let request = manager.send_request("x".repeat(500_000), Duration::from_millis(500));
        let result = tokio::time::timeout(Duration::from_secs(20), request).await;
        let stopped = !manager.is_healthy();
        manager.shutdown().await.unwrap(); // else a failure hangs on the write
        let error = result.expect("the write has a limit").unwrap_err().to_string();
        assert!(error.starts_with(super::super::sidecar::TIMED_OUT), "{error}");
        assert!(stopped);
    }

    #[test]
    fn test_request_serialization() {
        let request = Request::Generate {
            prompt: "test prompt".to_string(),
            max_tokens: Some(512),
            context_size: Some(2048),
            model_path: Some("/path/to/model.gguf".to_string()),
            temperature: Some(1.0),
            top_k: Some(64),
            top_p: Some(0.95),
            presence_penalty: Some(0.3),
            frequency_penalty: Some(0.0),
            repeat_penalty: Some(1.05),
            penalty_last_n: Some(256),
            stop_tokens: Some(vec!["<end_of_turn>".to_string()]),
        };

        let json = serde_json::to_string(&request).unwrap();
        assert!(json.contains("\"type\":\"generate\""));
        assert!(json.contains("\"prompt\":\"test prompt\""));
        assert!(json.contains("\"max_tokens\":512"));
        assert!(json.contains("\"temperature\":1.0"));
        assert!(json.contains("\"presence_penalty\":0.3"));
        assert!(json.contains("\"frequency_penalty\":0.0"));
        assert!(json.contains("\"repeat_penalty\":1.05"));
        assert!(json.contains("\"penalty_last_n\":256"));
    }

    #[test]
    fn test_response_deserialization() {
        let json = r#"{"type":"response","text":"generated text","error":null}"#;
        let response: Response = serde_json::from_str(json).unwrap();

        match response {
            Response::Response { text, error } => {
                assert_eq!(text, "generated text");
                assert!(error.is_none());
            }
            _ => panic!("Wrong response type"),
        }
    }

    #[test]
    fn test_error_response_deserialization() {
        let json = r#"{"type":"error","message":"something went wrong"}"#;
        let response: Response = serde_json::from_str(json).unwrap();

        match response {
            Response::Error { message } => {
                assert_eq!(message, "something went wrong");
            }
            _ => panic!("Wrong response type"),
        }
    }
}
