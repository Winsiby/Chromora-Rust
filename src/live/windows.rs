//! One opt-in capability per window; a local, current-user-only named pipe.
//! Short nonblocking transactions keep a stalled client from holding the UI.
use super::*;
use std::{
    fs::{File, OpenOptions},
    io::Write,
    mem::size_of,
    os::windows::{
        fs::OpenOptionsExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::Prefix,
    ptr::null_mut,
    thread,
};
use windows_sys::Win32::{
    Foundation::{
        ERROR_NO_DATA, ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED, ERROR_PIPE_LISTENING,
        INVALID_HANDLE_VALUE, LocalFree,
    },
    Security::{
        Authorization::{
            ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
            SDDL_REVISION_1,
        },
        EqualSid, GetTokenInformation, PSID, SECURITY_ATTRIBUTES,
        SECURITY_MAX_SID_SIZE, TOKEN_QUERY, TOKEN_USER, TokenUser,
    },
    Storage::FileSystem::{
        FILE_FLAG_FIRST_PIPE_INSTANCE, GetDriveTypeW, PIPE_ACCESS_DUPLEX, ReadFile, SECURITY_ANONYMOUS,
    },
    System::{
        Pipes::{
            ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, GetNamedPipeServerProcessId,
            PIPE_NOWAIT,
            PIPE_REJECT_REMOTE_CLIENTS, SetNamedPipeHandleState,
        },
        Threading::{GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION},
    },
};

fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(Some(0)).collect()
}

pub(super) fn local_drive(path: &Path) -> bool {
    let Some(Component::Prefix(prefix)) = path.components().next() else {
        return false;
    };
    let (Prefix::Disk(letter) | Prefix::VerbatimDisk(letter)) = prefix.kind() else {
        return false;
    };
    let path = wide(&format!("{}:\\", letter as char));
    // DRIVE_REMOVABLE, DRIVE_FIXED, DRIVE_CDROM, DRIVE_RAMDISK. Reject mapped
    // remote drives, UNC/device paths, and unknown/inaccessible volumes.
    matches!(unsafe { GetDriveTypeW(path.as_ptr()) }, 2 | 3 | 5 | 6)
}

fn pipe_name(id: &str) -> String {
    // Pipe names may be enumerable; never expose the capability itself there.
    let hash = crate::core::hex_lower(&Sha256::digest(id.as_bytes()));
    format!(r"\\.\pipe\Chromora.Local.v2.{hash}")
}

struct Allocation(*mut std::ffi::c_void);
impl Drop for Allocation {
    fn drop(&mut self) {
        // SAFETY: returned by Convert* or GetSecurityInfo with LocalAlloc ownership.
        unsafe {
            LocalFree(self.0);
        }
    }
}

fn with_sid<T>(f: impl FnOnce(PSID) -> io::Result<T>) -> io::Result<T> {
    with_process_sid(unsafe { GetCurrentProcess() }, f)
}

fn with_process_sid<T>(process: windows_sys::Win32::Foundation::HANDLE, f: impl FnOnce(PSID) -> io::Result<T>) -> io::Result<T> {
    // SAFETY: process token handle is owned until its RAII guard is dropped;
    // the aligned backing storage remains alive while f borrows the SID.
    unsafe {
        let mut raw = null_mut();
        if OpenProcessToken(process, TOKEN_QUERY, &mut raw) == 0 {
            return Err(io::Error::last_os_error());
        }
        let token = OwnedHandle::from_raw_handle(raw);
        const LEN: usize =
            (size_of::<TOKEN_USER>() + SECURITY_MAX_SID_SIZE as usize).div_ceil(size_of::<usize>());
        let mut data = [0usize; LEN];
        let mut returned = 0;
        if GetTokenInformation(
            token.as_raw_handle(),
            TokenUser,
            data.as_mut_ptr().cast(),
            size_of_val(&data) as u32,
            &mut returned,
        ) == 0
        {
            return Err(io::Error::last_os_error());
        }
        f((*data.as_ptr().cast::<TOKEN_USER>()).User.Sid)
    }
}

fn create(id: &str) -> io::Result<File> {
    let name = wide(&pipe_name(id));
    with_sid(|sid| {
        // SAFETY: NUL-terminated SID strings and a valid SECURITY_ATTRIBUTES
        // are used only for the duration of CreateNamedPipeW, which copies its ACL.
        unsafe {
            let mut string = null_mut();
            if ConvertSidToStringSidW(sid, &mut string) == 0 {
                return Err(io::Error::last_os_error());
            }
            let _sid_guard = Allocation(string.cast());
            let mut length = 0;
            while *string.add(length) != 0 {
                length += 1;
            }
            let owner = String::from_utf16_lossy(std::slice::from_raw_parts(string, length));
            let sddl = wide(&format!("O:{owner}D:P(A;;GA;;;{owner})"));
            let mut raw = null_mut();
            if ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                SDDL_REVISION_1,
                &mut raw,
                null_mut(),
            ) == 0
            {
                return Err(io::Error::last_os_error());
            }
            let _descriptor = Allocation(raw);
            let sa = SECURITY_ATTRIBUTES {
                nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: raw,
                bInheritHandle: 0,
            };
            let handle = CreateNamedPipeW(
                name.as_ptr(),
                PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE,
                PIPE_REJECT_REMOTE_CLIENTS | PIPE_NOWAIT,
                1,
                65536,
                65536,
                0,
                &sa,
            );
            if handle == INVALID_HANDLE_VALUE {
                return Err(io::Error::last_os_error());
            }
            Ok(File::from_raw_handle(handle))
        }
    })
}
fn check_owner(pipe: &File) -> io::Result<()> {
    with_sid(|current| {
        // Verify the process attached to this specific pipe before sending secrets.
        let mut pid = 0;
        if unsafe { GetNamedPipeServerProcessId(pipe.as_raw_handle(), &mut pid) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: the successful OpenProcess handle is exclusively owned here.
        let process = unsafe { OwnedHandle::from_raw_handle(handle) };
        with_process_sid(process.as_raw_handle(), |server| {
            if unsafe { EqualSid(server, current) } != 0 {
                Ok(())
            } else {
                Err(io::ErrorKind::PermissionDenied.into())
            }
        })
    })
}

const RETRY: Duration = Duration::from_millis(8);
fn running(end: Instant, stop: &AtomicBool) -> io::Result<()> {
    if stop.load(Ordering::Acquire) {
        return Err(io::ErrorKind::Interrupted.into());
    }
    if Instant::now() >= end {
        return Err(io::ErrorKind::TimedOut.into());
    }
    Ok(())
}
fn read_all(
    file: &mut File,
    mut bytes: &mut [u8],
    end: Instant,
    stop: &AtomicBool,
) -> io::Result<()> {
    while !bytes.is_empty() {
        running(end, stop)?;
        // Preserve the Win32 result. std::fs::File can convert a nonblocking
        // pipe's no-data status to a zero-length read, which is not an EOF.
        let mut received = 0;
        let count = bytes.len().min(MAX_RESPONSE) as u32;
        // SAFETY: the live synchronous pipe and the writable slice outlive ReadFile.
        let ok = unsafe {
            ReadFile(
                file.as_raw_handle(), bytes.as_mut_ptr(), count, &mut received, null_mut(),
            )
        };
        if ok == 0 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() != Some(ERROR_NO_DATA as i32) {
                return Err(error);
            }
            thread::sleep(RETRY);
        } else if received == 0 {
            // Peer never sends a zero-byte frame; bound idle reads by the deadline.
            thread::sleep(RETRY);
        } else {
            bytes = &mut bytes[received as usize..];
        }
    }
    Ok(())
}
fn write_all(file: &mut File, mut bytes: &[u8], end: Instant, stop: &AtomicBool) -> io::Result<()> {
    while !bytes.is_empty() {
        running(end, stop)?;
        match file.write(&bytes[..bytes.len().min(32768)]) {
            Ok(0) => thread::sleep(RETRY),
            Ok(n) => bytes = &bytes[n..],
            Err(e) => return Err(e),
        }
    }
    Ok(())
}
fn read_frame(pipe: &mut File, max: usize, end: Instant, stop: &AtomicBool) -> io::Result<Value> {
    let mut length = [0; 4];
    read_all(pipe, &mut length, end, stop)?;
    let count = u32::from_le_bytes(length) as usize;
    if count == 0 || count > max {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut bytes = vec![0; count];
    read_all(pipe, &mut bytes, end, stop)?;
    Ok(serde_json::from_slice(&bytes)?)
}
fn write_frame(
    pipe: &mut File,
    value: &Value,
    max: usize,
    end: Instant,
    stop: &AtomicBool,
) -> io::Result<()> {
    let bytes = serde_json::to_vec(value)?;
    if bytes.len() > max {
        return Err(io::ErrorKind::InvalidData.into());
    }
    write_all(pipe, &(bytes.len() as u32).to_le_bytes(), end, stop)?;
    write_all(pipe, &bytes, end, stop)
}

fn transact(
    pipe: &mut File,
    stop: &AtomicBool,
    id: &str,
    tx: &mpsc::SyncSender<Incoming>,
    ledger: &mut Ledger,
) -> io::Result<()> {
    let input = read_frame(
        pipe,
        MAX_REQUEST,
        Instant::now() + Duration::from_secs(3),
        stop,
    )?;
    let reply = ledger.execute(id, input, |request| {
        let expires = Instant::now() + Duration::from_secs(10);
        let (respond_to, rx) = mpsc::sync_channel(1);
        if tx
            .try_send(Incoming {
                request,
                respond_to,
                expires,
            })
            .is_err()
        {
            return error(
                "WORKSPACE_BUSY",
                "The editor is busy. Read the current state before retrying.",
            );
        }
        loop {
            if running(expires, stop).is_err() {
                return error(
                    "OUTCOME_UNKNOWN",
                    "Check the current state before retrying.",
                );
            }
            match rx.recv_timeout(Duration::from_millis(25)) {
                Ok(v) => return v,
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return error("NO_WORKSPACE", "The editor disconnected.");
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
        }
    });
    let end = Instant::now() + Duration::from_secs(5);
    write_frame(pipe, &reply, MAX_RESPONSE, end, stop)?;
    // DisconnectNamedPipe discards unread data. Wait for one acknowledgement
    // rather than allowing FlushFileBuffers to block indefinitely.
    read_all(pipe, &mut [0u8; 1], end, stop)
}

pub(super) fn start() -> io::Result<LiveServer> {
    let id = format!("ws_{}", uuid::Uuid::new_v4().simple());
    let mut pipe = create(&id)?;
    let (tx, inbox) = mpsc::sync_channel(1);
    let stop = Arc::new(AtomicBool::new(false));
    let server = LiveServer {
        id: id.clone(),
        inbox,
        stop: stop.clone(),
    };
    thread::Builder::new()
        .name("chromora-local-control".into())
        .spawn(move || {
            let mut ledger = Ledger::default();
            while !stop.load(Ordering::Acquire) {
                // SAFETY: single owning thread, non-overlapped PIPE_NOWAIT handle.
                // On the first call after disconnect, success indicates listening.
                let connected = unsafe { ConnectNamedPipe(pipe.as_raw_handle(), null_mut()) };
                if connected != 0 {
                    continue;
                }
                match io::Error::last_os_error().raw_os_error().map(|n| n as u32) {
                    Some(ERROR_PIPE_LISTENING) => {
                        thread::sleep(Duration::from_millis(30));
                        continue;
                    }
                    Some(ERROR_PIPE_CONNECTED) => {
                        let _ = transact(&mut pipe, &stop, &id, &tx, &mut ledger);
                    }
                    Some(ERROR_NO_DATA) => {}
                    _ => break,
                }
                unsafe {
                    DisconnectNamedPipe(pipe.as_raw_handle());
                }
            }
        })?;
    Ok(server)
}

fn request(req: &Value) -> io::Result<Value> {
    let name = pipe_name(req["workspace_id"].as_str().unwrap());
    let end = Instant::now() + Duration::from_secs(3);
    let mut pipe = loop {
        match OpenOptions::new()
            .read(true)
            .write(true)
            .security_qos_flags(SECURITY_ANONYMOUS)
            .open(&name)
        {
            Ok(file) => break file,
            Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY as i32) && Instant::now() < end => {
                thread::sleep(RETRY)
            }
            Err(e) => return Err(e),
        }
    };
    check_owner(&pipe)?;
    // SAFETY: this client owns pipe and sets only the documented wait mode.
    if unsafe {
        SetNamedPipeHandleState(pipe.as_raw_handle(), &PIPE_NOWAIT, null_mut(), null_mut())
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    let stop = AtomicBool::new(false);
    let end = Instant::now() + Duration::from_secs(18);
    write_frame(&mut pipe, req, MAX_REQUEST, end, &stop)?;
    let output = read_frame(&mut pipe, MAX_RESPONSE, end, &stop)?;
    let _ = write_all(&mut pipe, &[1], end, &stop);
    Ok(output)
}
pub(super) fn send(req: &Value) -> Value {
    match request(req) {
        Ok(reply) => reply,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            error("NO_WORKSPACE", "Open an authorized workspace in Chromora.")
        }
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
            error("PERMISSION_DENIED", "Workspace access denied.")
        }
        Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY as i32) => {
            error("WORKSPACE_BUSY", "The editor is busy.")
        }
        Err(_) => error(
            "OUTCOME_UNKNOWN",
            "Connection failed. Re-read the current state before retrying.",
        ),
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn same_user_session_round_trip_and_replay() {
        let server = start().unwrap();
        let msg = json!({"action":"patch_draft","version":2,"request_id":"retry","photo_id":"p_1",
            "workspace_id":server.workspace_id(),"base_revision":1,"add":{"blueSat":-8}});
        assert!(validate(&msg).is_ok(), "test request must reach the pipe");
        let worker = thread::spawn(move || [request(&msg), request(&msg)]);
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut n = 0;
        while !worker.is_finished() && Instant::now() < deadline {
            if let Some(request) = server.try_recv() {
                n += 1;
                request.respond(json!({"status":"draft_ready","draft_revision":1}));
            }
            thread::sleep(RETRY);
        }
        let results = worker.join().unwrap();
        assert_eq!(n, 1, "round trip results: {results:?}");
        for reply in results {
            assert_eq!(reply.unwrap()["status"], "draft_ready");
        }
    }
}

pub(super) fn matches_file(file: &File, expected: &Path) -> bool {
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_REPARSE_POINT, GetFileInformationByHandle,
        GetFinalPathNameByHandleW,
    };
    // SAFETY: file stays open; the buffer is measured in UTF-16 elements.
    unsafe {
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        if GetFileInformationByHandle(file.as_raw_handle(), &mut info) == 0
            || info.nNumberOfLinks != 1
            || info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
        {
            return false;
        }
        let mut buf = vec![0u16; 32768];
        let size =
            GetFinalPathNameByHandleW(file.as_raw_handle(), buf.as_mut_ptr(), buf.len() as u32, 0)
                as usize;
        if size == 0 || size >= buf.len() {
            return false;
        }
        PathBuf::from(std::ffi::OsString::from_wide(&buf[..size])) == expected
    }
}
