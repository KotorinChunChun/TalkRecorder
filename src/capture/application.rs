use std::{
    collections::HashSet,
    ffi::c_void,
    mem::size_of,
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
};

use anyhow::{Context, Result, ensure};
use windows::{
    Win32::{
        Foundation::{ERROR_NO_MORE_FILES, FILETIME, HANDLE, S_FALSE, WAIT_TIMEOUT},
        Media::Audio::IAudioClient,
        System::{
            Diagnostics::ToolHelp::{
                CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
                TH32CS_SNAPPROCESS,
            },
            Threading::{
                GetProcessTimes, OpenProcess, PROCESS_NAME_WIN32,
                PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, QueryFullProcessImageNameW,
                WaitForSingleObject,
            },
        },
    },
    core::{HRESULT, Interface, Owned, PWSTR},
};

use super::{ActiveSource, DeviceInfo};

struct ProcessEntry {
    pid: u32,
    executable: String,
}

fn session_id(pid: u32) -> std::io::Result<u32> {
    use windows_sys::Win32::System::RemoteDesktop::ProcessIdToSessionId;
    let mut session = 0;
    if unsafe { ProcessIdToSessionId(pid, &mut session) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(session)
}

fn same_session_processes() -> Result<Vec<ProcessEntry>> {
    let own_pid = std::process::id();
    let own_session = session_id(own_pid)?;
    let snapshot = unsafe { Owned::new(CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0)?) };
    let mut entry = PROCESSENTRY32W {
        dwSize: size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    unsafe { Process32FirstW(*snapshot, &mut entry)? };
    let mut entries = Vec::new();
    loop {
        let pid = entry.th32ProcessID;
        if pid != own_pid && session_id(pid).is_ok_and(|session| session == own_session) {
            let len = entry
                .szExeFile
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(entry.szExeFile.len());
            entries.push(ProcessEntry {
                pid,
                executable: String::from_utf16_lossy(&entry.szExeFile[..len]),
            });
        }
        if let Err(error) = unsafe { Process32NextW(*snapshot, &mut entry) } {
            if error.code() == ERROR_NO_MORE_FILES.to_hresult() {
                return Ok(entries);
            }
            return Err(error.into());
        }
    }
}

struct Process {
    handle: Owned<HANDLE>,
    pid: u32,
    path: String,
    creation_time: u64,
}

impl Process {
    fn open(pid: u32, buffer: &mut [u16]) -> Result<Self> {
        let handle = unsafe {
            Owned::new(OpenProcess(
                PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
                false,
                pid,
            )?)
        };
        let mut len = buffer.len() as u32;
        unsafe {
            QueryFullProcessImageNameW(
                *handle,
                PROCESS_NAME_WIN32,
                PWSTR(buffer.as_mut_ptr()),
                &mut len,
            )?
        };
        let path = String::from_utf16(&buffer[..len as usize])?;
        let mut created = FILETIME::default();
        let mut unused = [FILETIME::default(); 3];
        let [exit, kernel, user] = &mut unused;
        unsafe { GetProcessTimes(*handle, &mut created, exit, kernel, user)? };
        let creation_time =
            (u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime);
        Ok(Self {
            handle,
            pid,
            path,
            creation_time,
        })
    }
}

pub(super) fn enumerate() -> Result<Vec<DeviceInfo>> {
    let mut seen = HashSet::new();
    let mut choices = Vec::new();
    let mut path_buffer = vec![0u16; 32_768];
    for entry in same_session_processes()? {
        if let Ok(process) = Process::open(entry.pid, &mut path_buffer)
            && seen.insert(process.path.to_lowercase())
            && let Some(device) = DeviceInfo::application_selection(&process.path)
        {
            choices.push(device);
        }
    }
    choices.sort_unstable_by(|a, b| a.name.cmp(&b.name).then_with(|| a.id.cmp(&b.id)));
    Ok(choices)
}

pub(super) struct Target(Process);

impl Target {
    pub(super) fn find(path: &str) -> Result<Self> {
        let name = Path::new(path)
            .file_name()
            .context("アプリ名が不正です")?
            .to_string_lossy()
            .to_lowercase();
        let normalized = path.to_lowercase();
        let entries = same_session_processes()?;
        let mut path_buffer = vec![0u16; 32_768];
        let mut candidates: Vec<_> = entries
            .iter()
            .filter(|entry| entry.executable.to_lowercase() == name)
            .filter_map(|entry| Process::open(entry.pid, &mut path_buffer).ok())
            .filter(|process| process.path.to_lowercase() == normalized)
            .collect();
        candidates.sort_unstable_by_key(|process| (process.creation_time, process.pid));
        candidates
            .into_iter()
            .next()
            .map(Self)
            .with_context(|| format!("アプリの起動待ち: {path}"))
    }

    pub(super) fn source(&self) -> ActiveSource {
        let process = &self.0;
        ActiveSource {
            id: format!("{} (PID {})", process.path, process.pid),
            name: Path::new(&process.path)
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned(),
        }
    }

    pub(super) fn check_running(&self) -> Result<()> {
        ensure!(
            unsafe { WaitForSingleObject(*self.0.handle, 0) } == WAIT_TIMEOUT,
            "指定したアプリが終了しました。アプリの再起動を待ちます"
        );
        Ok(())
    }

    pub(super) fn activate(&self, stop: &AtomicBool) -> Result<Option<IAudioClient>> {
        self.check_running()?;
        let mut client = std::ptr::null_mut();
        // 呼び出し中だけ stop を参照する。成功時は SDK 側が COM の参照を1つ移譲する。
        let result = unsafe {
            talkrecorder_activate_application(
                self.0.pid,
                stop_requested,
                std::ptr::from_ref(stop).cast(),
                &mut client,
            )
        };
        result
            .ok()
            .context("指定アプリ向けのWASAPI音源を準備できません")?;
        if result == S_FALSE {
            return Ok(None);
        }
        ensure!(
            !client.is_null(),
            "アプリの音声インターフェイスがありません"
        );
        let client = unsafe { IAudioClient::from_raw(client) };
        self.check_running()?;
        Ok(Some(client))
    }
}

unsafe extern "C" {
    fn talkrecorder_activate_application(
        pid: u32,
        cancelled: unsafe extern "C" fn(*const c_void) -> bool,
        context: *const c_void,
        client: *mut *mut c_void,
    ) -> HRESULT;
}

unsafe extern "C" fn stop_requested(context: *const c_void) -> bool {
    unsafe { &*context.cast::<AtomicBool>() }.load(Ordering::Acquire)
}
