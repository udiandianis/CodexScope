//! Background CLI queries with explicit Windows console and window settings.
use std::{ffi::OsStr, io};

#[cfg(not(windows))]
pub use std::process::Child;

#[cfg(not(windows))]
pub fn spawn(program: &OsStr, args: &[&str]) -> io::Result<Child> {
    spawn_with_env(program, args, &[])
}

#[cfg(not(windows))]
pub fn spawn_with_env(program: &OsStr, args: &[&str], environment: &[(&str, &str)]) -> io::Result<Child> {
    use std::process::{Command, Stdio};
    Command::new(program).args(args).envs(environment.iter().copied()).stdin(Stdio::piped())
        .stdout(Stdio::piped()).stderr(Stdio::null()).spawn()
}

#[cfg(windows)]
mod windows {
    use super::*;
    use std::{ffi::c_void, fs::File, mem::{size_of, zeroed}, os::windows::{
        ffi::OsStrExt, io::{AsRawHandle, FromRawHandle, OwnedHandle},
        process::ExitStatusExt,
    }, process::ExitStatus, ptr::{null, null_mut}};
    use windows_sys::Win32::{
        Foundation::{SetHandleInformation, GENERIC_READ, GENERIC_WRITE,
            HANDLE, HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE, WAIT_OBJECT_0},
        Security::SECURITY_ATTRIBUTES,
        Storage::FileSystem::{CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING},
        System::{Console::{CreatePseudoConsole, ClosePseudoConsole, HPCON, COORD},
            Pipes::CreatePipe,
            Threading::{CreateProcessW,
            DeleteProcThreadAttributeList, GetExitCodeProcess,
            InitializeProcThreadAttributeList, TerminateProcess, UpdateProcThreadAttribute,
            WaitForSingleObject, CREATE_UNICODE_ENVIRONMENT,
            EXTENDED_STARTUPINFO_PRESENT, INFINITE, PROCESS_INFORMATION,
            PROC_THREAD_ATTRIBUTE_HANDLE_LIST, PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE,
            STARTF_USESHOWWINDOW, STARTF_USESTDHANDLES,
            STARTUPINFOEXW}},
    };

    struct PseudoConsole { handle: HPCON, _input: OwnedHandle }
    impl Drop for PseudoConsole {
        fn drop(&mut self) { unsafe { ClosePseudoConsole(self.handle); } }
    }
    fn pseudo_console(security: &SECURITY_ATTRIBUTES) -> io::Result<PseudoConsole> {
        let (input_read, input_write) = inherited_pipe(false, security)?;
        let (output_read, output_write) = inherited_pipe(true, security)?;
        let mut handle = 0;
        let result = unsafe { CreatePseudoConsole(COORD { X: 120, Y: 30 },
            input_read.as_raw_handle(), output_write.as_raw_handle(), 0, &mut handle) };
        if result < 0 { return Err(io::Error::other(format!("CreatePseudoConsole failed: {result:#x}"))); }
        // Drain console rendering independently of the raw protocol stdout.
        // This also lets ClosePseudoConsole complete without an output deadlock.
        std::thread::spawn(move || {
            let mut output = File::from(output_read);
            let _ = io::copy(&mut output, &mut io::sink());
        });
        Ok(PseudoConsole { handle, _input: input_write })
    }

    pub struct Child {
        process: OwnedHandle,
        _console: PseudoConsole,
        pub stdin: Option<File>,
        pub stdout: Option<File>,
    }

    impl Child {
        pub fn kill(&mut self) -> io::Result<()> {
            if unsafe { TerminateProcess(self.process.as_raw_handle(), 1) } == 0 {
                Err(io::Error::last_os_error())
            } else { Ok(()) }
        }
        pub fn wait(&mut self) -> io::Result<ExitStatus> {
            if unsafe { WaitForSingleObject(self.process.as_raw_handle(), INFINITE) } != WAIT_OBJECT_0 {
                return Err(io::Error::last_os_error());
            }
            let mut code = 0;
            if unsafe { GetExitCodeProcess(self.process.as_raw_handle(), &mut code) } == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(ExitStatus::from_raw(code))
        }
    }

    impl Drop for Child {
        fn drop(&mut self) {
            // Protocol errors and timeouts must not leave a query process alive.
            if unsafe { WaitForSingleObject(self.process.as_raw_handle(), 0) } != WAIT_OBJECT_0 {
                let _ = self.kill();
                let _ = self.wait();
            }
        }
    }

    fn inherited_pipe(parent_reads: bool, security: &SECURITY_ATTRIBUTES) -> io::Result<(OwnedHandle, OwnedHandle)> {
        let (mut read, mut write) = (null_mut(), null_mut());
        if unsafe { CreatePipe(&mut read, &mut write, security, 0) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let read = unsafe { OwnedHandle::from_raw_handle(read) };
        let write = unsafe { OwnedHandle::from_raw_handle(write) };
        let parent = if parent_reads { &read } else { &write };
        if unsafe { SetHandleInformation(parent.as_raw_handle(), HANDLE_FLAG_INHERIT, 0) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok((read, write))
    }

    // Quote argv for CreateProcess/MSVCRT, preserving spaces and backslashes.
    fn quote(argument: &OsStr) -> Vec<u16> {
        let mut result = vec![b'"' as u16];
        let mut slashes = 0;
        for ch in argument.encode_wide() {
            if ch == b'\\' as u16 { slashes += 1; continue; }
            if ch == b'"' as u16 {
                result.extend(std::iter::repeat_n(b'\\' as u16, slashes * 2 + 1));
            } else {
                result.extend(std::iter::repeat_n(b'\\' as u16, slashes));
            }
            result.push(ch);
            slashes = 0;
        }
        result.extend(std::iter::repeat_n(b'\\' as u16, slashes * 2));
        result.push(b'"' as u16);
        result
    }

    pub fn spawn(program: &OsStr, args: &[&str]) -> io::Result<Child> {
        spawn_with_env(program, args, &[])
    }

    pub fn spawn_with_env(program: &OsStr, args: &[&str], environment: &[(&str, &str)]) -> io::Result<Child> {
        // Build a child-only environment; never change the application's or
        // user's environment while other refresh threads are running.
        let environment = if environment.is_empty() { None } else {
            if environment.iter().any(|(name, value)| name.is_empty() || name.contains(['=', '\0']) || value.contains('\0')) {
                return Err(io::Error::new(io::ErrorKind::InvalidInput, "Invalid query environment"));
            }
            let mut entries: Vec<_> = std::env::vars_os().filter(|(name, _)|
                !environment.iter().any(|(key, _)| name.to_string_lossy().eq_ignore_ascii_case(key))).collect();
            entries.extend(environment.iter().map(|(name, value)| ((*name).into(), (*value).into())));
            entries.sort_by_cached_key(|(name, _)| name.to_string_lossy().to_uppercase());
            let mut block = Vec::new();
            for (name, value) in entries {
                block.extend(name.encode_wide());
                block.push(b'=' as u16);
                block.extend(value.encode_wide());
                block.push(0);
            }
            block.push(0);
            Some(block)
        };
        // Attach a headless console explicitly. Hiding the initial window is
        // insufficient when the system delegates console creation to Windows
        // Terminal. Descendants can inherit this console without a UI host.
        let mut executable: Vec<u16> = program.encode_wide().collect();
        if executable.contains(&0) || args.iter().any(|arg| arg.contains('\0')) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "NUL in query command"));
        }
        executable.push(0);
        let mut command = quote(program);
        for arg in args {
            command.push(b' ' as u16);
            command.extend(quote(OsStr::new(arg)));
        }
        command.push(0);
        let security = SECURITY_ATTRIBUTES { nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: null_mut(), bInheritHandle: 1 };
        let (input_read, input_write) = inherited_pipe(false, &security)?;
        let (output_read, output_write) = inherited_pipe(true, &security)?;
        let nul: Vec<u16> = OsStr::new("NUL").encode_wide().chain(Some(0)).collect();
        let error_handle = unsafe { CreateFileW(nul.as_ptr(), GENERIC_READ | GENERIC_WRITE,
            FILE_SHARE_READ | FILE_SHARE_WRITE, &security, OPEN_EXISTING, FILE_ATTRIBUTE_NORMAL, null_mut()) };
        if error_handle == INVALID_HANDLE_VALUE { return Err(io::Error::last_os_error()); }
        let error_handle = unsafe { OwnedHandle::from_raw_handle(error_handle) };
        let handles: [HANDLE; 3] = [input_read.as_raw_handle(), output_write.as_raw_handle(), error_handle.as_raw_handle()];
        let console = pseudo_console(&security)?;

        // Restrict inherited handles so concurrent Codex and Antigravity
        // queries cannot hold each other's pipe endpoints open.
        let mut bytes = 0;
        unsafe { InitializeProcThreadAttributeList(null_mut(), 2, 0, &mut bytes); }
        let mut attributes = vec![0usize; bytes.div_ceil(size_of::<usize>())];
        let list = attributes.as_mut_ptr().cast();
        if unsafe { InitializeProcThreadAttributeList(list, 2, 0, &mut bytes) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let outcome = (|| {
            if unsafe { UpdateProcThreadAttribute(list, 0, PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
                handles.as_ptr() as *const c_void, size_of::<[HANDLE; 3]>(), null_mut(), null()) } == 0 {
                return Err(io::Error::last_os_error());
            }
            if unsafe { UpdateProcThreadAttribute(list, 0, PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE as usize,
                console.handle as *const c_void, size_of::<HPCON>(), null_mut(), null()) } == 0 {
                return Err(io::Error::last_os_error());
            }
            let mut startup: STARTUPINFOEXW = unsafe { zeroed() };
            startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
            startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES | STARTF_USESHOWWINDOW;
            startup.StartupInfo.wShowWindow = 0; // SW_HIDE
            startup.StartupInfo.hStdInput = handles[0];
            startup.StartupInfo.hStdOutput = handles[1];
            startup.StartupInfo.hStdError = handles[2];
            startup.lpAttributeList = list;
            let mut info: PROCESS_INFORMATION = unsafe { zeroed() };
            let started = unsafe { CreateProcessW(executable.as_ptr(), command.as_mut_ptr(), null(), null(), 1,
                CREATE_UNICODE_ENVIRONMENT | EXTENDED_STARTUPINFO_PRESENT,
                environment.as_ref().map_or(null(), |block| block.as_ptr().cast()),
                null(), &startup.StartupInfo, &mut info) };
            if started == 0 { return Err(io::Error::last_os_error()); }
            let process = unsafe { OwnedHandle::from_raw_handle(info.hProcess) };
            drop(unsafe { OwnedHandle::from_raw_handle(info.hThread) });
            Ok(Child { process, _console: console, stdin: Some(File::from(input_write)), stdout: Some(File::from(output_read)) })
        })();
        unsafe { DeleteProcThreadAttributeList(list); }
        outcome
    }
}

#[cfg(windows)]
pub use windows::{spawn, spawn_with_env, Child};
