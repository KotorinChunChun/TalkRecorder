//! speech.cpp の C API、所有権とエラー変換。ポインターはこの境界から出さない。
use super::{SpeechSettings, TranscriptSegment, verify_haas};
use anyhow::{Context, Result, bail, ensure};
use libloading::Library;
use std::{
    ffi::{CStr, CString, c_char, c_int, c_void},
    path::Path,
};

// speech.h の speech_option。既存の 4.x API で共通。
const TIMESTAMPS: c_int = 8;
const VAD_THRESHOLD: c_int = 39;
const MIN_SPEECH_MS: c_int = 40;
const SPEECH_PAD_MS: c_int = 42;

pub(super) struct Models {
    // フィールドの宣言順に解放する。DLL はモデルより長く保持する。
    vad: Owned,
    haas: Option<Owned>,
    native: Native,
}

impl Models {
    pub(super) fn load(settings: &SpeechSettings) -> Result<Self> {
        if settings.uses_haas15() {
            verify_haas(&settings.haas_model)?;
        }
        let native = Native::load(settings.runtime_path())?;
        if settings.uses_haas15() {
            // 対応コミットの製品版文字列は旧リリースと同じため ABI を確認する。
            ensure!(
                native.api_minor >= 8,
                "Haas v1.5 には対応版の speech.cpp が必要です"
            );
        }
        let vad = native.model(&settings.vad_model, true)?;
        let haas = if settings.haas_enabled {
            Some(native.model(&settings.haas_model, false)?)
        } else {
            None
        };
        Ok(Self { vad, haas, native })
    }

    pub(super) fn version(&self) -> String {
        self.native.version()
    }

    pub(super) fn detect(
        &self,
        samples: &[f32],
        rate: u32,
        min_secs: f64,
        settings: &SpeechSettings,
    ) -> Result<Vec<TranscriptSegment>> {
        let request = self.native.request(&self.vad, samples, rate)?;
        self.native.check(unsafe {
            (self.native.set_float)(request.ptr, VAD_THRESHOLD, settings.vad_threshold)
        })?;
        self.native.check(unsafe {
            (self.native.set_int)(
                request.ptr,
                MIN_SPEECH_MS,
                (min_secs * 1000.0).round() as i64,
            )
        })?;
        let pad = settings.pad_before_secs.max(settings.pad_after_secs);
        self.native.check(unsafe {
            (self.native.set_int)(request.ptr, SPEECH_PAD_MS, (pad * 1000.0).round() as i64)
        })?;
        self.native
            .check(unsafe { (self.native.detect)(request.ptr) })?;
        self.native.regions(&request)
    }

    pub(super) fn transcribe(
        &self,
        samples: &[f32],
        rate: u32,
    ) -> Result<Option<(String, Vec<TranscriptSegment>)>> {
        let Some(model) = self.haas.as_ref() else {
            return Ok(None);
        };
        let request = self.native.request(model, samples, rate)?;
        self.native
            .check(unsafe { (self.native.set_bool)(request.ptr, TIMESTAMPS, 1) })?;
        self.native
            .check(unsafe { (self.native.transcribe)(request.ptr) })?;
        let result = unsafe { (self.native.result)(request.ptr) };
        ensure!(!result.is_null(), "STT の結果がありません");
        let text = c_string(unsafe { (self.native.text)(result) });
        if text.trim().is_empty() {
            return Ok(None);
        }
        Ok(Some((text, self.native.regions(&request)?)))
    }
}

type Ptr = *mut c_void;
type Free = unsafe extern "C" fn(Ptr);
type StatusFn = unsafe extern "C" fn(Ptr) -> c_int;
struct Native {
    api_minor: c_int,
    model_load: unsafe extern "C" fn(*const c_char, Ptr, *mut Ptr) -> c_int,
    model_free: Free,
    params_new: unsafe extern "C" fn(*mut Ptr) -> c_int,
    params_free: Free,
    params_device: unsafe extern "C" fn(Ptr, *const c_char) -> c_int,
    params_threads: unsafe extern "C" fn(Ptr, c_int) -> c_int,
    request_new: unsafe extern "C" fn(Ptr, *mut Ptr) -> c_int,
    request_free: Free,
    set_audio: unsafe extern "C" fn(Ptr, *const f32, usize, c_int) -> c_int,
    set_float: unsafe extern "C" fn(Ptr, c_int, f64) -> c_int,
    set_int: unsafe extern "C" fn(Ptr, c_int, i64) -> c_int,
    set_bool: unsafe extern "C" fn(Ptr, c_int, c_int) -> c_int,
    detect: StatusFn,
    transcribe: StatusFn,
    result: unsafe extern "C" fn(Ptr) -> Ptr,
    segment_count: unsafe extern "C" fn(Ptr) -> usize,
    segment: unsafe extern "C" fn(Ptr, usize, *mut f64, *mut f64, *mut *const c_char) -> c_int,
    text: unsafe extern "C" fn(Ptr) -> *const c_char,
    last_error: unsafe extern "C" fn() -> *const c_char,
    version_fn: unsafe extern "C" fn() -> *const c_char,
    _library: Library,
}

struct Owned {
    ptr: Ptr,
    free: Free,
}
impl Drop for Owned {
    fn drop(&mut self) {
        unsafe { (self.free)(self.ptr) };
    }
}

impl Native {
    fn load(path: &Path) -> Result<Self> {
        ensure!(
            path.is_file(),
            "speech.cpp DLL がありません: {}。scripts/Prepare-Speech.ps1 で準備してください",
            path.display()
        );
        // ABI を確認してから他の関数を呼ぶ。モデル・要求は DLL より先に解放する。
        unsafe {
            let library = Library::new(path)
                .with_context(|| format!("音声 DLL を読み込めません: {}", path.display()))?;
            let major =
                library.get::<unsafe extern "C" fn() -> c_int>(b"speech_api_version_major\0")?;
            let minor =
                library.get::<unsafe extern "C" fn() -> c_int>(b"speech_api_version_minor\0")?;
            let api_minor = minor();
            ensure!(
                major() == 4 && api_minor >= 1,
                "speech.cpp C API 4.1 以降（major 4）が必要です"
            );
            macro_rules! symbol {
                ($name:literal) => {
                    *library.get(concat!($name, "\0").as_bytes())?
                };
            }
            Ok(Self {
                api_minor,
                model_load: symbol!("speech_model_load"),
                model_free: symbol!("speech_model_free"),
                params_new: symbol!("speech_load_params_new"),
                params_free: symbol!("speech_load_params_free"),
                params_device: symbol!("speech_load_params_set_device"),
                params_threads: symbol!("speech_load_params_set_threads"),
                request_new: symbol!("speech_request_new"),
                request_free: symbol!("speech_request_free"),
                set_audio: symbol!("speech_request_set_audio"),
                set_float: symbol!("speech_request_set_float"),
                set_int: symbol!("speech_request_set_int"),
                set_bool: symbol!("speech_request_set_bool"),
                detect: symbol!("speech_detect"),
                transcribe: symbol!("speech_transcribe"),
                result: symbol!("speech_request_result"),
                segment_count: symbol!("speech_result_segment_count"),
                segment: symbol!("speech_result_segment"),
                text: symbol!("speech_result_text"),
                last_error: symbol!("speech_last_error"),
                version_fn: symbol!("speech_version"),
                _library: library,
            })
        }
    }
    fn check(&self, status: c_int) -> Result<()> {
        if status != 0 {
            bail!(
                "speech.cpp エラー {status}: {}",
                c_string(unsafe { (self.last_error)() })
            );
        }
        Ok(())
    }
    fn version(&self) -> String {
        c_string(unsafe { (self.version_fn)() })
    }
    fn model(&self, path: &Path, cpu: bool) -> Result<Owned> {
        ensure!(path.is_file(), "音声モデルがありません: {}", path.display());
        let path = CString::new(
            path.to_str()
                .context("モデルパスは有効な Unicode が必要です")?,
        )?;
        let mut params = std::ptr::null_mut();
        self.check(unsafe { (self.params_new)(&mut params) })?;
        let params = Owned {
            ptr: params,
            free: self.params_free,
        };
        if cpu {
            self.check(unsafe { (self.params_device)(params.ptr, c"cpu".as_ptr()) })?;
            self.check(unsafe { (self.params_threads)(params.ptr, 1) })?;
        }
        let mut model = std::ptr::null_mut();
        self.check(unsafe { (self.model_load)(path.as_ptr(), params.ptr, &mut model) })?;
        ensure!(!model.is_null(), "モデルの取得結果が空です");
        Ok(Owned {
            ptr: model,
            free: self.model_free,
        })
    }
    fn request(&self, model: &Owned, samples: &[f32], rate: u32) -> Result<Owned> {
        let mut request = std::ptr::null_mut();
        self.check(unsafe { (self.request_new)(model.ptr, &mut request) })?;
        ensure!(!request.is_null(), "解析要求の取得結果が空です");
        let request = Owned {
            ptr: request,
            free: self.request_free,
        };
        self.check(unsafe {
            (self.set_audio)(request.ptr, samples.as_ptr(), samples.len(), rate as c_int)
        })?;
        Ok(request)
    }
    fn regions(&self, request: &Owned) -> Result<Vec<TranscriptSegment>> {
        let result = unsafe { (self.result)(request.ptr) };
        ensure!(!result.is_null(), "音声解析の結果がありません");
        let count = unsafe { (self.segment_count)(result) };
        ensure!(count <= 100_000, "音声解析の区間数が上限を超えました");
        (0..count)
            .map(|index| {
                let (mut start, mut end) = (0.0, 0.0);
                let mut text = std::ptr::null();
                self.check(unsafe {
                    (self.segment)(result, index, &mut start, &mut end, &mut text)
                })?;
                ensure!(
                    start.is_finite() && end.is_finite() && end >= start,
                    "音声解析の区間時刻が不正です"
                );
                Ok(TranscriptSegment {
                    start_secs: start,
                    end_secs: end,
                    text: c_string(text),
                })
            })
            .collect()
    }
}

fn c_string(pointer: *const c_char) -> String {
    if pointer.is_null() {
        String::new()
    } else {
        unsafe { CStr::from_ptr(pointer) }
            .to_string_lossy()
            .into_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;
    #[test]
    fn missing_dll_is_a_failure_not_a_silence_result() {
        assert!(Native::load(Path::new("nonexistent-speech.dll")).is_err());
    }
    #[test]
    fn incompatible_dll_is_rejected_before_model_symbols_are_used() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("wrong_api.rs");
        let dll = temp.path().join(if cfg!(windows) {
            "wrong_api.dll"
        } else {
            "wrong_api.so"
        });
        std::fs::write(&source, "#[unsafe(no_mangle)] pub extern \"C\" fn speech_api_version_major() -> i32 { 3 }\n#[unsafe(no_mangle)] pub extern \"C\" fn speech_api_version_minor() -> i32 { 1 }\n").unwrap();
        let result = Command::new("rustc")
            .args(["--edition", "2024", "--crate-type", "cdylib"])
            .arg(&source)
            .arg("-o")
            .arg(&dll)
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        let error = Native::load(&dll)
            .err()
            .expect("非互換 DLL を受理してはいけません");
        assert!(
            error.to_string().contains("C API 4.1"),
            "関数探索より先に ABI を拒否する必要があります: {error:#}"
        );
    }
}
