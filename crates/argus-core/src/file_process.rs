//! Per-process file changes from a private kernel FileIo ETW session.
//!
//! The session records file creates, writes and deletes with the process that
//! issued them. It is only started by the privileged service; ordinary hosts
//! read the service's recent-event snapshot instead. Session names include the
//! build kind so a development run never stops an installed one's session.

use std::cell::UnsafeCell;
use std::collections::{HashMap, VecDeque};
use std::ffi::c_void;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{
    ERROR_ALREADY_EXISTS, ERROR_CANCELLED, ERROR_SUCCESS, GetLastError,
};
use windows::Win32::System::Com::CoCreateGuid;
use windows::Win32::System::Diagnostics::Etw::{
    CONTROLTRACE_HANDLE, CloseTrace, ControlTraceW, EVENT_RECORD, EVENT_TRACE_CONTROL_QUERY,
    EVENT_TRACE_CONTROL_STOP, EVENT_TRACE_FLAG_DISK_FILE_IO, EVENT_TRACE_FLAG_FILE_IO,
    EVENT_TRACE_FLAG_FILE_IO_INIT, EVENT_TRACE_LOGFILEW, EVENT_TRACE_PROPERTIES,
    EVENT_TRACE_REAL_TIME_MODE, EVENT_TRACE_SYSTEM_LOGGER_MODE, FileIoGuid, OpenTraceW,
    PROCESS_TRACE_MODE_EVENT_RECORD, PROCESS_TRACE_MODE_REAL_TIME, PROCESSTRACE_HANDLE,
    ProcessTrace, StartTraceW, WNODE_FLAG_TRACED_GUID,
};
use windows::Win32::System::Threading::{ALL_PROCESSOR_GROUPS, GetActiveProcessorCount};
use windows::core::{PCWSTR, PWSTR};

use crate::paths::PathResolver;
use crate::util::{AlignedBuf, from_wide, wide};

/// Classic kernel FileIo event types (the event descriptor's opcode).
const EVENT_NAME: u8 = 0;
const EVENT_CREATE_NAME: u8 = 32;
const EVENT_DELETE_NAME: u8 = 35;
const EVENT_CREATE: u8 = 64;
const EVENT_CLOSE: u8 = 66;
const EVENT_WRITE: u8 = 68;
const EVENT_DELETE: u8 = 70;

/// `NtCreateFile` packs the disposition in the top byte of CreateOptions.
const DISPOSITION_SHIFT: u32 = 24;
const FILE_CREATE: u8 = 2;
const FILE_DIRECTORY_FILE: u32 = 0x1;

/// Bounded recent history returned to clients; older changes fall out.
const MAX_EVENTS: usize = 2048;
const MAX_OBJECTS: usize = 8192;
const MAX_PATH_CHARS: usize = 512;
/// Repeated writes to the same file within this window collapse into one entry.
const DEDUPE_WINDOW_US: u64 = 2_000_000;
const INVALID_TRACE: u64 = u64::MAX;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FileChangeKind {
    Edit,
    Add,
    Delete,
}

impl FileChangeKind {
    pub fn code(self) -> u8 {
        match self {
            Self::Edit => 0,
            Self::Add => 1,
            Self::Delete => 2,
        }
    }

    pub fn from_code(code: u8) -> Option<Self> {
        match code {
            0 => Some(Self::Edit),
            1 => Some(Self::Add),
            2 => Some(Self::Delete),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileEvent {
    pub seq: u64,
    pub pid: u32,
    pub elapsed_us: u64,
    pub kind: FileChangeKind,
    pub path: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FileSnapshot {
    pub epoch: String,
    pub elapsed_us: u64,
    pub events: Vec<FileEvent>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileStartError {
    pub stage: &'static str,
    pub code: u32,
}

struct FileLog {
    epoch: String,
    start: Instant,
    next_seq: u64,
    events: VecDeque<FileEvent>,
    recent: HashMap<(u32, String, u8), u64>,
}

impl FileLog {
    fn new() -> Option<Self> {
        Some(Self {
            epoch: format!("{:?}", unsafe { CoCreateGuid() }.ok()?),
            start: Instant::now(),
            next_seq: 0,
            events: VecDeque::new(),
            recent: HashMap::new(),
        })
    }

    fn push(&mut self, pid: u32, kind: FileChangeKind, path: String) {
        if pid <= 4 || path.is_empty() {
            return;
        }
        let elapsed_us = self.start.elapsed().as_micros().min(u64::MAX as u128) as u64;
        let code = kind.code();
        let key = (pid, path.clone(), code);
        if let Some(&at) = self.recent.get(&key)
            && elapsed_us.saturating_sub(at) < DEDUPE_WINDOW_US
        {
            return;
        }
        if self.recent.len() >= MAX_EVENTS * 2 {
            self.recent.clear();
        }
        self.recent.insert(key, elapsed_us);
        self.next_seq = self.next_seq.saturating_add(1);
        self.events.push_back(FileEvent {
            seq: self.next_seq,
            pid,
            elapsed_us,
            kind,
            path,
        });
        while self.events.len() > MAX_EVENTS {
            self.events.pop_front();
        }
    }

    fn snapshot(&self) -> FileSnapshot {
        FileSnapshot {
            epoch: self.epoch.clone(),
            elapsed_us: self.start.elapsed().as_micros().min(u64::MAX as u128) as u64,
            events: self.events.iter().cloned().collect(),
        }
    }
}

struct ConsumerContext {
    log: Arc<Mutex<FileLog>>,
    /// Consumer-thread only state; both maps are touched only by `on_event`.
    resolver: UnsafeCell<PathResolver>,
    objects: UnsafeCell<HashMap<u64, String>>,
}

struct SendPtr(*mut ConsumerContext);

// Ownership of the boxed context moves once to the ProcessTrace thread, which
// frees it when ProcessTrace returns.
unsafe impl Send for SendPtr {}

impl SendPtr {
    fn into_raw(self) -> *mut ConsumerContext {
        self.0
    }
}

impl ConsumerContext {
    fn new(log: Arc<Mutex<FileLog>>) -> Self {
        Self {
            log,
            resolver: UnsafeCell::new(PathResolver::new()),
            objects: UnsafeCell::new(HashMap::new()),
        }
    }

    /// Records a change for `pid` after mapping the kernel's NT path to a
    /// drive-letter path. Directory opens and non-file devices are ignored.
    unsafe fn record(&self, pid: u32, kind: FileChangeKind, native: &str) {
        if native.is_empty() || pid <= 4 {
            return;
        }
        let resolver = unsafe { &mut *self.resolver.get() };
        let path = match resolver.dos_path_fresh(native) {
            Some(path) => path,
            None => native.to_owned(),
        };
        if !is_file_path(&path) {
            return;
        }
        if let Ok(mut log) = self.log.lock() {
            log.push(pid, kind, path);
        }
    }

    unsafe fn remember(&self, object: u64, native: &str) {
        if object == 0 || native.is_empty() {
            return;
        }
        let resolver = unsafe { &mut *self.resolver.get() };
        let path = resolver
            .dos_path_fresh(native)
            .unwrap_or_else(|| native.to_owned());
        let objects = unsafe { &mut *self.objects.get() };
        if objects.len() >= MAX_OBJECTS {
            objects.clear();
        }
        objects.insert(object, path);
    }

    unsafe fn lookup(&self, key: u64, fallback: u64) -> Option<String> {
        let objects = unsafe { &*self.objects.get() };
        objects
            .get(&key)
            .or_else(|| objects.get(&fallback))
            .cloned()
    }

    unsafe fn forget(&self, object: u64, key: u64) {
        let objects = unsafe { &mut *self.objects.get() };
        objects.remove(&object);
        objects.remove(&key);
    }
}

fn is_file_path(path: &str) -> bool {
    let bytes = path.as_bytes();
    let drive = bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'\\' | b'/');
    let unc = path.starts_with(r"\\");
    (drive || unc) && !path.ends_with('\\') && !path.ends_with('/')
}

/// A live kernel FileIo trace and its bounded event log.
pub struct FileTracker {
    session: CONTROLTRACE_HANDLE,
    trace: PROCESSTRACE_HANDLE,
    log: Arc<Mutex<FileLog>>,
    consumer: Option<JoinHandle<()>>,
    next_health: Instant,
    lost: (u32, u32),
}

impl FileTracker {
    pub fn try_start(session_name: &str) -> Result<Self, FileStartError> {
        let mut props = Properties::new(session_name)?;
        let name = wide(session_name);
        let mut session = CONTROLTRACE_HANDLE::default();
        let mut status =
            unsafe { StartTraceW(&mut session, PCWSTR(name.as_ptr()), props.as_mut()) };
        if status == ERROR_ALREADY_EXISTS {
            stop_session(session_name);
            props = Properties::new(session_name)?;
            status = unsafe { StartTraceW(&mut session, PCWSTR(name.as_ptr()), props.as_mut()) };
        }
        if status != ERROR_SUCCESS {
            return Err(FileStartError {
                stage: "start",
                code: status.0,
            });
        }

        let log = match FileLog::new() {
            Some(log) => Arc::new(Mutex::new(log)),
            None => {
                stop_session(session_name);
                return Err(FileStartError {
                    stage: "identity",
                    code: 0,
                });
            }
        };
        let ctx_raw = Box::into_raw(Box::new(ConsumerContext::new(log.clone())));
        let mut logger = name.clone();
        let mut logfile = EVENT_TRACE_LOGFILEW {
            LoggerName: PWSTR(logger.as_mut_ptr()),
            Context: ctx_raw.cast::<c_void>(),
            ..Default::default()
        };
        logfile.Anonymous1.ProcessTraceMode =
            PROCESS_TRACE_MODE_REAL_TIME | PROCESS_TRACE_MODE_EVENT_RECORD;
        logfile.Anonymous2.EventRecordCallback = Some(on_event);
        let trace = unsafe { OpenTraceW(&mut logfile) };
        if trace.Value == INVALID_TRACE {
            let error = unsafe { GetLastError() };
            unsafe {
                drop(Box::from_raw(ctx_raw));
            }
            stop_session(session_name);
            return Err(FileStartError {
                stage: "open",
                code: error.0,
            });
        }
        let handle = trace.Value;
        let ctx_ptr = SendPtr(ctx_raw);
        let consumer = match std::thread::Builder::new()
            .name("argus-etw-files".into())
            .spawn(move || unsafe {
                crate::privilege::lower_current_thread_priority();
                let result = ProcessTrace(&[PROCESSTRACE_HANDLE { Value: handle }], None, None);
                drop(Box::from_raw(ctx_ptr.into_raw()));
                if result != ERROR_SUCCESS && result != ERROR_CANCELLED {
                    crate::diagnostics::warn(
                        "file ETW ProcessTrace",
                        crate::diagnostics::code(result.0),
                    );
                }
            }) {
            Ok(thread) => thread,
            Err(error) => {
                unsafe {
                    let _ = CloseTrace(trace);
                    drop(Box::from_raw(ctx_raw));
                }
                stop_session(session_name);
                return Err(FileStartError {
                    stage: "consumer",
                    code: error.raw_os_error().unwrap_or_default() as u32,
                });
            }
        };
        Ok(Self {
            session,
            trace,
            log,
            consumer: Some(consumer),
            next_health: Instant::now() + Duration::from_secs(30),
            lost: (0, 0),
        })
    }

    pub fn is_active(&self) -> bool {
        self.consumer
            .as_ref()
            .is_some_and(|thread| !thread.is_finished())
    }

    /// Recent changes plus the session clock; `None` once the consumer stopped.
    pub fn snapshot(&mut self) -> Option<FileSnapshot> {
        self.report_health();
        if !self.is_active() {
            return None;
        }
        self.log.lock().ok().map(|log| log.snapshot())
    }

    fn report_health(&mut self) {
        let now = Instant::now();
        if now < self.next_health {
            return;
        }
        self.next_health = now + Duration::from_secs(30);
        let mut properties = Properties::empty();
        let status = unsafe {
            ControlTraceW(
                self.session,
                PCWSTR::null(),
                properties.as_mut(),
                EVENT_TRACE_CONTROL_QUERY,
            )
        };
        if status != ERROR_SUCCESS {
            return;
        }
        let properties = unsafe { &*properties.as_mut() };
        let lost = (properties.EventsLost, properties.RealTimeBuffersLost);
        if lost != self.lost {
            crate::diagnostics::warn(
                "file ETW event loss",
                format!("events_lost={}; realtime_buffers_lost={}", lost.0, lost.1),
            );
            self.lost = lost;
        }
    }
}

impl Drop for FileTracker {
    fn drop(&mut self) {
        let mut props = Properties::empty();
        unsafe {
            let _ = ControlTraceW(
                self.session,
                PCWSTR::null(),
                props.as_mut(),
                EVENT_TRACE_CONTROL_STOP,
            );
            let _ = CloseTrace(self.trace);
        }
        if let Some(consumer) = self.consumer.take() {
            let _ = consumer.join();
        }
    }
}

/// Stops the session by name, whoever started it.
pub fn stop_session(session_name: &str) {
    let mut props = Properties::empty();
    let name = wide(session_name);
    unsafe {
        let _ = ControlTraceW(
            CONTROLTRACE_HANDLE::default(),
            PCWSTR(name.as_ptr()),
            props.as_mut(),
            EVENT_TRACE_CONTROL_STOP,
        );
    }
}

struct Properties(AlignedBuf);

impl Properties {
    fn new(session_name: &str) -> Result<Self, FileStartError> {
        let guid = unsafe { CoCreateGuid() }.map_err(|error| FileStartError {
            stage: "identity",
            code: error.code().0 as u32,
        })?;
        let mut properties = Self::with_name(session_name);
        let value = unsafe { &mut *properties.as_mut() };
        // A private system logger has its own GUID, separate from the reserved
        // NT Kernel Logger and other profiling sessions.
        value.Wnode.Guid = guid;
        value.LogFileMode |= EVENT_TRACE_SYSTEM_LOGGER_MODE;
        value.EnableFlags = EVENT_TRACE_FLAG_DISK_FILE_IO
            | EVENT_TRACE_FLAG_FILE_IO
            | EVENT_TRACE_FLAG_FILE_IO_INIT;
        Ok(properties)
    }

    fn empty() -> Self {
        Self::with_name("")
    }

    fn with_name(session_name: &str) -> Self {
        let name_room = (session_name.encode_utf16().count() + 1).max(1024) * 2;
        let size = size_of::<EVENT_TRACE_PROPERTIES>() + name_room;
        let mut buf = AlignedBuf::with_capacity(size);
        let props = unsafe { &mut *(buf.as_mut_ptr() as *mut EVENT_TRACE_PROPERTIES) };
        props.Wnode.BufferSize = size as u32;
        props.Wnode.Flags = WNODE_FLAG_TRACED_GUID;
        // QueryPerformanceCounter timestamps.
        props.Wnode.ClientContext = 1;
        props.LogFileMode = EVENT_TRACE_REAL_TIME_MODE;
        props.FlushTimer = 1;
        let cpus = unsafe { GetActiveProcessorCount(ALL_PROCESSOR_GROUPS) }.clamp(1, 256);
        // File events are much more frequent than network traffic; keep enough
        // buffers to avoid dropping bursts during builds and installs.
        props.BufferSize = 64;
        props.MinimumBuffers = (cpus * 2).clamp(16, 64);
        props.MaximumBuffers = cpus.saturating_mul(4).clamp(128, 512);
        props.LoggerNameOffset = size_of::<EVENT_TRACE_PROPERTIES>() as u32;
        Self(buf)
    }

    fn as_mut(&mut self) -> *mut EVENT_TRACE_PROPERTIES {
        self.0.as_mut_ptr().cast()
    }
}

unsafe extern "system" fn on_event(record: *mut EVENT_RECORD) {
    if record.is_null() {
        return;
    }
    let r = unsafe { &*record };
    if r.EventHeader.ProviderId != FileIoGuid || r.UserContext.is_null() {
        return;
    }
    let opcode = r.EventHeader.EventDescriptor.Opcode;
    let pid = r.EventHeader.ProcessId;
    let data = if r.UserData.is_null() || r.UserDataLength == 0 {
        &[][..]
    } else {
        unsafe {
            std::slice::from_raw_parts(r.UserData as *const u8, usize::from(r.UserDataLength))
        }
    };
    let ctx = unsafe { &*(r.UserContext as *const ConsumerContext) };
    match opcode {
        EVENT_NAME | EVENT_CREATE_NAME | EVENT_DELETE_NAME => {
            // FileObject (u64) followed by a NUL-terminated UTF-16 path.
            let Some(object) = u64_at(data, 0) else {
                return;
            };
            let Some(native) = wide_at(data, 8) else {
                return;
            };
            unsafe { ctx.remember(object, &native) };
            if opcode == EVENT_DELETE_NAME {
                unsafe { ctx.record(pid, FileChangeKind::Delete, &native) };
            }
        }
        EVENT_CREATE => {
            // IrpPtr (u64), FileObject (u64), TTID, CreateOptions,
            // FileAttributes, ShareAccess (u32 each), then OpenPath.
            let Some(object) = u64_at(data, 8) else {
                return;
            };
            let Some(options) = u32_at(data, 20) else {
                return;
            };
            let Some(native) = wide_at(data, 32) else {
                return;
            };
            unsafe { ctx.remember(object, &native) };
            let flags = options & !(0xff << DISPOSITION_SHIFT);
            if flags & FILE_DIRECTORY_FILE != 0 {
                return;
            }
            let disposition = ((options >> DISPOSITION_SHIFT) & 0xff) as u8;
            if disposition == FILE_CREATE {
                unsafe { ctx.record(pid, FileChangeKind::Add, &native) };
            }
        }
        EVENT_WRITE => {
            // Offset (u64), IrpPtr, FileObject, FileKey, TTID (u64 each),
            // IoSize and IoFlags (u32 each).
            let Some(file_object) = u64_at(data, 16) else {
                return;
            };
            let Some(file_key) = u64_at(data, 24) else {
                return;
            };
            let Some(size) = u32_at(data, 40) else {
                return;
            };
            if size == 0 {
                return;
            }
            if let Some(path) = unsafe { ctx.lookup(file_key, file_object) } {
                unsafe { ctx.record(pid, FileChangeKind::Edit, &path) };
            }
        }
        EVENT_DELETE => {
            // IrpPtr, FileObject, FileKey, ExtraInfo (u64 each), TTID, InfoClass.
            let Some(file_object) = u64_at(data, 8) else {
                return;
            };
            let Some(file_key) = u64_at(data, 16) else {
                return;
            };
            if let Some(path) = unsafe { ctx.lookup(file_key, file_object) } {
                unsafe { ctx.record(pid, FileChangeKind::Delete, &path) };
            }
        }
        EVENT_CLOSE => {
            // IrpPtr, FileObject, FileKey (u64 each), TTID (u32).
            if let (Some(object), Some(key)) = (u64_at(data, 8), u64_at(data, 16)) {
                unsafe { ctx.forget(object, key) };
            }
        }
        _ => {}
    }
}

fn u32_at(data: &[u8], offset: usize) -> Option<u32> {
    let bytes = data.get(offset..offset + 4)?;
    Some(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

fn u64_at(data: &[u8], offset: usize) -> Option<u64> {
    let bytes = data.get(offset..offset + 8)?;
    Some(u64::from_le_bytes([
        bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
    ]))
}

fn wide_at(data: &[u8], offset: usize) -> Option<String> {
    let rest = data.get(offset..)?;
    if rest.len() < 2 {
        return None;
    }
    let units: Vec<u16> = rest
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| u16::from_le_bytes(*pair))
        .collect();
    let text = from_wide(&units);
    if text.is_empty() || text.chars().count() > MAX_PATH_CHARS {
        return None;
    }
    Some(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn create_payload(object: u64, options: u32, path: &str) -> Vec<u8> {
        let mut data = Vec::new();
        data.extend_from_slice(&0x1000u64.to_le_bytes()); // IrpPtr
        data.extend_from_slice(&object.to_le_bytes());
        data.extend_from_slice(&0x2000u32.to_le_bytes()); // TTID
        data.extend_from_slice(&options.to_le_bytes());
        data.extend_from_slice(&0u32.to_le_bytes()); // FileAttributes
        data.extend_from_slice(&0u32.to_le_bytes()); // ShareAccess
        data.extend(
            path.encode_utf16()
                .chain(std::iter::once(0))
                .flat_map(u16::to_le_bytes),
        );
        data
    }

    fn name_payload(object: u64, path: &str) -> Vec<u8> {
        let mut data = object.to_le_bytes().to_vec();
        data.extend(
            path.encode_utf16()
                .chain(std::iter::once(0))
                .flat_map(u16::to_le_bytes),
        );
        data
    }

    fn write_payload(object: u64, key: u64, size: u32) -> Vec<u8> {
        let mut data = Vec::new();
        data.extend_from_slice(&0u64.to_le_bytes()); // Offset
        data.extend_from_slice(&0x1000u64.to_le_bytes()); // IrpPtr
        data.extend_from_slice(&object.to_le_bytes());
        data.extend_from_slice(&key.to_le_bytes());
        data.extend_from_slice(&0u64.to_le_bytes()); // TTID
        data.extend_from_slice(&size.to_le_bytes());
        data.extend_from_slice(&0u32.to_le_bytes()); // IoFlags
        data
    }

    fn delete_payload(object: u64, key: u64) -> Vec<u8> {
        let mut data = Vec::new();
        data.extend_from_slice(&0x1000u64.to_le_bytes()); // IrpPtr
        data.extend_from_slice(&object.to_le_bytes());
        data.extend_from_slice(&key.to_le_bytes());
        data.extend_from_slice(&0u64.to_le_bytes()); // ExtraInfo
        data.extend_from_slice(&0u32.to_le_bytes()); // TTID
        data.extend_from_slice(&0u32.to_le_bytes()); // InfoClass
        data
    }

    fn record(pid: u32, opcode: u8, data: &mut [u8], ctx: &ConsumerContext) -> EVENT_RECORD {
        let mut record = EVENT_RECORD {
            UserContext: (ctx as *const ConsumerContext).cast_mut().cast(),
            UserData: data.as_mut_ptr().cast(),
            UserDataLength: data.len() as u16,
            ..Default::default()
        };
        record.EventHeader.ProviderId = FileIoGuid;
        record.EventHeader.ProcessId = pid;
        record.EventHeader.EventDescriptor.Opcode = opcode;
        record
    }

    #[test]
    fn create_write_and_delete_events_are_classified_per_process() {
        let log = Arc::new(Mutex::new(FileLog::new().unwrap()));
        let ctx = ConsumerContext::new(log.clone());
        let path = r"\??\C:\Work\report.txt";

        let mut create = create_payload(0x10, 2 << DISPOSITION_SHIFT, path);
        let mut event = record(42, EVENT_CREATE, &mut create, &ctx);
        unsafe { on_event(&mut event) };
        let mut write = write_payload(0x10, 0x10, 4096);
        let mut event = record(42, EVENT_WRITE, &mut write, &ctx);
        unsafe { on_event(&mut event) };
        let mut delete = delete_payload(0x10, 0x10);
        let mut event = record(42, EVENT_DELETE, &mut delete, &ctx);
        unsafe { on_event(&mut event) };

        let events = log.lock().unwrap().snapshot().events;
        let kinds: Vec<_> = events.iter().map(|event| event.kind).collect();
        assert_eq!(
            kinds,
            vec![
                FileChangeKind::Add,
                FileChangeKind::Edit,
                FileChangeKind::Delete
            ]
        );
        assert!(events.iter().all(|event| event.pid == 42));
        assert!(
            events
                .iter()
                .all(|event| event.path == r"C:\Work\report.txt")
        );
    }

    #[test]
    fn directory_opens_and_zero_length_writes_are_ignored() {
        let log = Arc::new(Mutex::new(FileLog::new().unwrap()));
        let ctx = ConsumerContext::new(log.clone());
        let mut directory = create_payload(
            0x20,
            (2 << DISPOSITION_SHIFT) | FILE_DIRECTORY_FILE,
            r"\??\C:\Work",
        );
        let mut event = record(42, EVENT_CREATE, &mut directory, &ctx);
        unsafe { on_event(&mut event) };
        let mut name = name_payload(0x30, r"\??\C:\Work\empty.txt");
        let mut event = record(42, EVENT_CREATE_NAME, &mut name, &ctx);
        unsafe { on_event(&mut event) };
        let mut write = write_payload(0x30, 0x30, 0);
        let mut event = record(42, EVENT_WRITE, &mut write, &ctx);
        unsafe { on_event(&mut event) };
        assert!(log.lock().unwrap().snapshot().events.is_empty());
    }

    #[test]
    fn repeated_writes_collapse_and_unrelated_providers_are_ignored() {
        let log = Arc::new(Mutex::new(FileLog::new().unwrap()));
        let ctx = ConsumerContext::new(log.clone());
        let mut name = name_payload(0x40, r"\??\C:\Work\log.txt");
        let mut event = record(42, EVENT_CREATE_NAME, &mut name, &ctx);
        unsafe { on_event(&mut event) };
        for _ in 0..4 {
            let mut write = write_payload(0x40, 0x40, 128);
            let mut event = record(42, EVENT_WRITE, &mut write, &ctx);
            unsafe { on_event(&mut event) };
        }
        let mut write = write_payload(0x40, 0x40, 128);
        let mut event = record(42, EVENT_WRITE, &mut write, &ctx);
        event.EventHeader.ProviderId = windows::core::GUID::default();
        unsafe { on_event(&mut event) };
        let events = log.lock().unwrap().snapshot().events;
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].kind, FileChangeKind::Edit);
    }

    #[test]
    fn file_paths_keep_drive_and_unc_files_only() {
        assert!(is_file_path(r"C:\Work\a.txt"));
        assert!(is_file_path(r"\\server\share\a.txt"));
        assert!(!is_file_path(r"C:\Work\"));
        assert!(!is_file_path(r"\Device\NamedPipe\x"));
        assert!(!is_file_path(""));
    }
}
