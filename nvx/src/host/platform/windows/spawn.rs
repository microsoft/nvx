//! The spawns of OpenVMM, which pass it no handle of the caller but those that they list, and
//! the processes that they launch.

use std::ffi::{OsStr, OsString};
use std::io;
use std::marker::PhantomData;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsHandle, OwnedHandle};
use std::path::Path;
use std::time::Duration;
use std::{mem, ptr};

use windows_sys::Win32::Foundation::{
    GetHandleInformation, HANDLE, HANDLE_FLAG_INHERIT, SetHandleInformation, WAIT_OBJECT_0,
    WAIT_TIMEOUT,
};
use windows_sys::Win32::System::JobObjects::{
    CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JobObjectExtendedLimitInformation, SetInformationJobObject,
};
use windows_sys::Win32::System::Threading::{
    CREATE_BREAKAWAY_FROM_JOB, CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW,
    CREATE_UNICODE_ENVIRONMENT, CreateProcessW, DeleteProcThreadAttributeList,
    EXTENDED_STARTUPINFO_PRESENT, GetExitCodeProcess, INFINITE, InitializeProcThreadAttributeList,
    LPPROC_THREAD_ATTRIBUTE_LIST, PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
    PROC_THREAD_ATTRIBUTE_JOB_LIST, PROCESS_CREATION_FLAGS, PROCESS_INFORMATION,
    STARTF_USESTDHANDLES, STARTUPINFOEXW, TerminateProcess, UpdateProcThreadAttribute,
    WaitForSingleObject,
};

use super::process::{ProcessHandle, creation_time};
use super::{owned, raw, wide, wide_path};
use crate::host::platform::check_working_dir;
use crate::host::platform::inherit::{Inherited, lock_spawns};
use crate::host::platform::unconfirmed_exit;

/// An OpenVMM process launched by this caller, held through its process handle, and, for a
/// foreground spawn, through the job that ends it once this is dropped, as [`owning_job`]
/// describes.
pub(crate) struct LaunchedProcess {
    /// Process handle retained for termination and waiting.
    pub(super) process: OwnedHandle,
    /// Numeric process identifier reported to instance state.
    pid: u32,
    /// The only handle of the job that ends the process once it closes, which a foreground spawn
    /// creates; `None` for a detached one.
    _owner: Option<OwnedHandle>,
}

impl LaunchedProcess {
    /// Returns the numeric process identifier.
    pub(crate) fn id(&self) -> u32 {
        self.pid
    }

    /// Holds the process through a handle of its own, which outlives this one, and returns it
    /// with the process's creation time.
    pub(crate) fn pin(&self) -> io::Result<(ProcessHandle, u64)> {
        let process = self.process.try_clone()?;
        let start_time = creation_time(&process)?;
        Ok((
            ProcessHandle {
                process,
                terminate: true,
            },
            start_time,
        ))
    }

    /// Terminates this owned child and waits for its exit before releasing its handle.
    pub(crate) fn terminate_and_wait(self) -> io::Result<()> {
        // SAFETY: CreateProcessW returned the owned handle with full access.
        let termination = if unsafe { TerminateProcess(raw(&self.process), 1) } == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        };
        // SAFETY: the process handle stays open for the whole wait.
        if unsafe { WaitForSingleObject(raw(&self.process), INFINITE) } == WAIT_OBJECT_0 {
            return Ok(());
        }
        let wait = io::Error::last_os_error();
        Err(unconfirmed_exit(termination, wait))
    }

    /// Waits up to `timeout` for the process to exit, and returns its exit status if it has,
    /// as `Popen.wait` reads it with `GetExitCodeProcess`.
    #[cfg_attr(
        not(feature = "cli"),
        allow(
            dead_code,
            reason = "only the CLI's one-shot runs wait for the status of the VMMs that they start"
        )
    )]
    pub(crate) fn wait_timeout(&self, timeout: Duration) -> io::Result<Option<u32>> {
        let milliseconds = u32::try_from(timeout.as_millis()).unwrap_or(INFINITE - 1);
        // SAFETY: CreateProcessW returned the handle with full access.
        match unsafe { WaitForSingleObject(raw(&self.process), milliseconds) } {
            WAIT_OBJECT_0 => {}
            WAIT_TIMEOUT => return Ok(None),
            _ => return Err(io::Error::last_os_error()),
        }
        let mut status = 0u32;
        // SAFETY: as above, and the output pointer is valid.
        if unsafe { GetExitCodeProcess(raw(&self.process), &mut status) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Some(status))
    }
}

/// Owns an initialized process-thread attribute list, which borrows the handles of its attributes
/// for `'a`, so that they outlive every use of the list.
struct AttributeList<'a> {
    /// Backing storage, kept `usize`-aligned for the opaque list structure.
    buffer: Vec<usize>,
    /// The handles that the list's attributes point to.
    handles: PhantomData<&'a [HANDLE]>,
}

impl<'a> AttributeList<'a> {
    /// Allocates and initializes a list with room for `count` attributes.
    fn new(count: u32) -> io::Result<Self> {
        let mut size = 0;
        // SAFETY: a null list with a size pointer only queries the required size.
        unsafe { InitializeProcThreadAttributeList(ptr::null_mut(), count, 0, &mut size) };
        let mut buffer = vec![0; size.div_ceil(mem::size_of::<usize>())];
        // SAFETY: the buffer holds at least `size` bytes.
        if unsafe {
            InitializeProcThreadAttributeList(buffer.as_mut_ptr().cast(), count, 0, &mut size)
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            buffer,
            handles: PhantomData,
        })
    }

    /// Returns the mutable opaque-list pointer used by Win32 process APIs.
    fn as_ptr(&mut self) -> LPPROC_THREAD_ATTRIBUTE_LIST {
        self.buffer.as_mut_ptr().cast()
    }

    /// Sets `attribute`, such as `PROC_THREAD_ATTRIBUTE_HANDLE_LIST`, to `handles`.
    ///
    /// Fails with the error that `UpdateProcThreadAttribute` reports, such as for an attribute
    /// that the system does not support, or for one more than the list has room for.
    fn update(&mut self, attribute: u32, handles: &'a [HANDLE]) -> io::Result<()> {
        // SAFETY: the list was initialized in `new`, and the system refuses an attribute beyond its
        // room. `handles`, which the list borrows for `'a`, stays alive and unchanged while the
        // list is used, as `CreateProcessW` uses it.
        if unsafe {
            UpdateProcThreadAttribute(
                self.as_ptr(),
                0,
                attribute as usize,
                handles.as_ptr().cast(),
                mem::size_of_val(handles),
                ptr::null_mut(),
                ptr::null(),
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

impl Drop for AttributeList<'_> {
    fn drop(&mut self) {
        // SAFETY: the list was initialized in `new`.
        unsafe { DeleteProcThreadAttributeList(self.as_ptr()) };
    }
}

/// Makes `handle`, which the caller keeps open, inheritable by the processes that the caller
/// creates with inheritance.
///
/// Fails with the error that `SetHandleInformation` reports, such as for a handle that is not
/// open, and then leaves the handle as it was.
pub(super) fn mark_inheritable(handle: HANDLE) -> io::Result<()> {
    // SAFETY: the call takes the handle by value and dereferences no memory of the caller; a
    // handle that is not open makes it fail.
    if unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Handles of a caller that a spawn makes inheritable for as long as it needs them, and whose
/// earlier inheritability it restores when dropped. The spawn holds a [`SpawnLock`] meanwhile, so
/// that no other spawn of a VMM takes their temporary inheritability for their own.
///
/// [`SpawnLock`]: crate::host::platform::inherit::SpawnLock
struct InheritableForSpawn {
    /// Each handle, and whether it was inheritable before.
    handles: Vec<(HANDLE, bool)>,
}

impl InheritableForSpawn {
    /// Makes each of `handles`, which the caller keeps open until this is dropped, inheritable.
    ///
    /// Fails if a handle cannot be, and then restores the handles that it changed.
    fn new(handles: &[HANDLE]) -> io::Result<Self> {
        let mut inheritable = Self {
            handles: Vec::with_capacity(handles.len()),
        };
        for &handle in handles {
            let mut flags = 0;
            // SAFETY: the handle is open, and the output pointer is valid.
            if unsafe { GetHandleInformation(handle, &mut flags) } == 0 {
                return Err(io::Error::last_os_error());
            }
            mark_inheritable(handle)?;
            inheritable
                .handles
                .push((handle, flags & HANDLE_FLAG_INHERIT != 0));
        }
        Ok(inheritable)
    }
}

impl Drop for InheritableForSpawn {
    fn drop(&mut self) {
        for &(handle, inheritable) in &self.handles {
            let flags = if inheritable { HANDLE_FLAG_INHERIT } else { 0 };
            // SAFETY: the caller keeps the handle open until this is dropped. A handle whose flag
            // cannot be restored stays inheritable, which only widens what later spawns without a
            // handle list may inherit.
            unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, flags) };
        }
    }
}

/// Starts OpenVMM, in the job object `job`, if any, which [`create_log_job`] creates for the log
/// of its standard output: as `mode` says, without the caller's console, so that it outlives the
/// caller, or in the foreground, in the caller's console and in a job of its own that ends it with
/// the caller, as [`owning_job`] describes.
///
/// `std::process::Command` lets the child inherit every inheritable handle of the caller. A
/// caller whose own standard output is a pipe, such as a phase process whose parent collects
/// its output, would then hand that pipe to OpenVMM, and the parent would wait for the VM to
/// exit before seeing end-of-file. The handle list restricts inheritance to `stdio` and the
/// caller's handles `inherit`, which keep their values in the child.
///
/// A handle in the list must be inheritable while the process is created. The `stdio` handles
/// are inheritable from here until the spawn closes them, and the handles `inherit` from here
/// until the spawn restores their earlier inheritability, right after the process is created.
/// The spawn holds a [`SpawnLock`] throughout that window, so spawns of VMMs run it one at a time,
/// and two that allow the same handle restore what it was before either. A process that the caller
/// spawns concurrently without a handle list, as `std::process` does, inherits them if it is
/// created in that window, and holds them until it exits, the log of OpenVMM's standard output and
/// error among them, unless the caller spawns it under a `SpawnLock`; a process that it spawns with
/// a handle list does not.
///
/// OpenVMM starts in `job`, which the process attribute that names it assigns before OpenVMM
/// runs, and which every process that OpenVMM starts then joins too, but no process that the
/// caller spawns. The handle of `job` is inheritable for the whole window, from before the
/// `stdio` handles until after the spawn closes them, so that a process that inherits the log in
/// the window inherits the job too, and keeps it open while it holds the log: [`log_claim_held`]
/// then decides the log's claim by the processes of the job, of which that process is none. The
/// spawn closes its own handle of `job` before it returns. A foreground OpenVMM also joins its
/// owning job, which nests in `job`, as jobs nest in the jobs of the processes in them, and whose
/// handle, which is never inheritable, the returned [`LaunchedProcess`] holds.
///
/// Fails with [`io::ErrorKind::InvalidInput`] for a working directory beyond Windows' limit or
/// for a batch file, as [`refuse_batch_file`] says. The path of `program` may be longer than that
/// limit, as [`spawn_listed`] says.
///
/// [`create_log_job`]: crate::host::platform::windows::create_log_job
/// [`SpawnLock`]: crate::host::platform::inherit::SpawnLock
/// [`log_claim_held`]: crate::host::platform::windows::log_claim_held
pub(crate) fn spawn_with_stdio(
    program: &Path,
    arguments: &[OsString],
    working_dir: &Path,
    stdio: [OwnedHandle; 3],
    inherit: &[Inherited<'_>],
    mode: SpawnMode,
    job: Option<OwnedHandle>,
) -> io::Result<LaunchedProcess> {
    spawn_listed(
        program,
        arguments,
        Some(working_dir),
        stdio.map(Some),
        inherit,
        mode,
        job,
    )
}

/// Whether the child stays in the caller's console and job.
pub(crate) enum SpawnMode {
    /// Keeps the caller's console, process group, and job membership, and starts in an
    /// [`owning_job`] too, which ends the child once the [`LaunchedProcess`] that the spawn returns
    /// is dropped, or the caller ends.
    Foreground,
    /// Starts without a console, in a new process group.
    Detached {
        /// Leaves the caller's job when that job permits breakaway.
        breakaway_from_job: bool,
    },
}

impl SpawnMode {
    /// Returns the creation flags of a child that starts as the mode says.
    fn flags(&self) -> PROCESS_CREATION_FLAGS {
        match self {
            Self::Foreground => 0,
            Self::Detached { breakaway_from_job } => {
                CREATE_NEW_PROCESS_GROUP
                    | CREATE_NO_WINDOW
                    | if *breakaway_from_job {
                        CREATE_BREAKAWAY_FROM_JOB
                    } else {
                        0
                    }
            }
        }
    }
}

/// Creates the job that owns a foreground child: it limits no resource, but ends every process
/// in it, the child and any process that the child starts, which cannot break away from it, once
/// its last handle closes. That handle is the caller's alone: no name leads to the job, and its
/// handle is not inheritable, so no process inherits it, even in the window of another spawn.
/// Windows closes it when the caller ends, whatever ends the caller, such as a
/// `TerminateProcess` that gives it no chance to stop the child, so that the child never outlives
/// the caller.
///
/// A child of a caller in a job of its own starts in that job too, unless the job lets it break
/// away, and its owning job then nests in the caller's, as Windows nests jobs since Windows 8,
/// when neither sets limits on the user interface. The caller's job, too, can end the child.
fn owning_job() -> io::Result<OwnedHandle> {
    // SAFETY: null attributes give the job the default security and a handle that is not
    // inheritable, and a null name leaves it unnamed.
    let job = owned(unsafe { CreateJobObjectW(ptr::null(), ptr::null()) })
        .ok_or_else(io::Error::last_os_error)?;
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    // SAFETY: the handle is a new job object with every access, and the information has the size
    // given.
    if unsafe {
        SetInformationJobObject(
            raw(&job),
            JobObjectExtendedLimitInformation,
            (&raw const limits).cast(),
            mem::size_of_val(&limits) as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(job)
}

/// Starts `program` with `arguments` in `working_dir`, or in the caller's working directory, as
/// `mode` says, with the handles `stdio` as its standard handles, a missing one null, and the
/// caller's handles `inherit`, and no other handle of the caller, in the job object `job`, if
/// any, and, in the foreground, in its [`owning_job`] too, as [`spawn_with_stdio`] describes.
/// Fails with [`io::ErrorKind::InvalidInput`] for a working directory beyond Windows' limit or
/// for a batch file, as [`refuse_batch_file`] says.
///
/// The path of `program` may be of any length: unlike a working directory, `CreateProcessW` takes
/// an application name of `MAX_PATH` or more UTF-16 code units in the extended-length form, in
/// which [`wide_path`] encodes it from the legacy limit on. Its command line names it as it is.
fn spawn_listed(
    program: &Path,
    arguments: &[OsString],
    working_dir: Option<&Path>,
    stdio: [Option<OwnedHandle>; 3],
    inherit: &[Inherited<'_>],
    mode: SpawnMode,
    job: Option<OwnedHandle>,
) -> io::Result<LaunchedProcess> {
    refuse_batch_file(program)?;
    let application = wide_path(program)?;
    let mut command_line = command_line(program.as_os_str(), arguments)?;
    let directory = working_dir
        .map(|path| -> io::Result<Vec<u16>> {
            let path = std::path::absolute(path)?;
            check_working_dir(&path)
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
            Ok(wide(&path))
        })
        .transpose()?;
    let owner = match mode {
        SpawnMode::Foreground => Some(owning_job()?),
        SpawnMode::Detached { .. } => None,
    };
    // No handle may be inheritable for this spawn outside the lock. Locals are dropped in the
    // reverse of their order, so every return restores the handles `inherit`, closes the `stdio`
    // handles and then the job's, which it moves here for that, before it releases the lock.
    let lock = lock_spawns();
    // The job's handle is inheritable before any other, and closes after them all.
    let job = job;
    if let Some(job) = &job {
        mark_inheritable(raw(job))?;
    }
    let stdio = stdio;
    let standard = stdio
        .each_ref()
        .map(|handle| handle.as_ref().map_or(ptr::null_mut(), raw));
    let mut handles: Vec<HANDLE> = standard
        .into_iter()
        .filter(|handle| !handle.is_null())
        .collect();
    for &handle in &handles {
        mark_inheritable(handle)?;
    }
    let standard_handles = handles.len();
    for inherited in inherit {
        let handle = raw(&inherited.as_handle());
        // A handle that the list names twice fails the spawn.
        if !handles.contains(&handle) {
            handles.push(handle);
        }
    }
    let inheritable = InheritableForSpawn::new(&handles[standard_handles..])?;
    // The child joins the job of its log, and then its owning job, which nests in the first.
    let mut jobs = [ptr::null_mut(); 2];
    let mut listed = 0;
    for listed_job in [&job, &owner].into_iter().flatten() {
        jobs[listed] = raw(listed_job);
        listed += 1;
    }
    let jobs = &jobs[..listed];
    // A list cannot be empty: a child that inherits no handle at all is created without one, and
    // without inheritance.
    let lists = u32::from(!handles.is_empty()) + u32::from(!jobs.is_empty());
    let mut attributes = if lists == 0 {
        None
    } else {
        Some(AttributeList::new(lists)?)
    };
    let mut startup = STARTUPINFOEXW::default();
    startup.StartupInfo.cb = mem::size_of::<STARTUPINFOEXW>() as u32;
    let mut flags = mode.flags() | CREATE_UNICODE_ENVIRONMENT;
    if let Some(attributes) = &mut attributes {
        if !handles.is_empty() {
            attributes.update(PROC_THREAD_ATTRIBUTE_HANDLE_LIST, &handles)?;
            startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
            startup.StartupInfo.hStdInput = standard[0];
            startup.StartupInfo.hStdOutput = standard[1];
            startup.StartupInfo.hStdError = standard[2];
        }
        if !jobs.is_empty() {
            // `job` and `owner` keep the handles of `jobs` open.
            attributes.update(PROC_THREAD_ATTRIBUTE_JOB_LIST, jobs)?;
        }
        startup.lpAttributeList = attributes.as_ptr();
        flags |= EXTENDED_STARTUPINFO_PRESENT;
    }
    let mut information = PROCESS_INFORMATION::default();
    #[cfg(test)]
    super::tests::in_window();
    // SAFETY: every string is NUL-terminated, the command line is mutable, and the startup
    // information and attribute list stay alive for the call.
    let created = unsafe {
        CreateProcessW(
            application.as_ptr(),
            command_line.as_mut_ptr(),
            ptr::null(),
            ptr::null(),
            i32::from(!handles.is_empty()),
            flags,
            ptr::null(),
            directory
                .as_ref()
                .map_or(ptr::null(), |directory| directory.as_ptr()),
            &startup.StartupInfo,
            &mut information,
        )
    };
    let created = if created == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    };
    // The child holds its own copies of the handles now, and is in its jobs, so the caller's need
    // not be inheritable any longer, and the window closes.
    drop(inheritable);
    drop(stdio);
    drop(job);
    drop(lock);
    created?;
    drop(owned(information.hThread));
    let process = owned(information.hProcess).ok_or_else(|| {
        io::Error::other(crate::Error::new(
            crate::ErrorKind::StillRunning,
            "CreateProcessW succeeded but returned no process handle to confirm exit",
        ))
    })?;
    Ok(LaunchedProcess {
        process,
        pid: information.dwProcessId,
        _owner: owner,
    })
}

/// Refuses `program` if it is a batch file, which `CreateProcessW` runs through `cmd.exe`.
/// `cmd.exe` parses the command line by rules of its own, under which an argument that holds `&`
/// or `|`, as a path may, starts another command, and the quoting of [`command_line`], which
/// follows the C runtime's rules, does not prevent that. Tells a batch file as `std::process` does,
/// by the last four characters of the program's full path name: `.bat` or `.cmd` in any case, so
/// a file named only `.cmd` is one too.
fn refuse_batch_file(program: &Path) -> io::Result<()> {
    let full = std::path::absolute(program)?;
    let bytes = full.as_os_str().as_encoded_bytes();
    let suffix = &bytes[bytes.len().saturating_sub(4)..];
    if suffix.eq_ignore_ascii_case(b".bat") || suffix.eq_ignore_ascii_case(b".cmd") {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "cannot start the batch file {}: Windows runs batch files through cmd.exe, which \
                 would read their arguments as shell syntax",
                program.display()
            ),
        ));
    }
    Ok(())
}

/// Builds a NUL-terminated command line that the Microsoft C runtime splits back into
/// `program` and `arguments`.
pub(super) fn command_line(program: &OsStr, arguments: &[OsString]) -> io::Result<Vec<u16>> {
    let mut line = Vec::new();
    for (index, argument) in std::iter::once(program)
        .chain(arguments.iter().map(OsString::as_os_str))
        .enumerate()
    {
        if index > 0 {
            line.push(u16::from(b' '));
        }
        append_argument(&mut line, argument, index == 0)?;
    }
    line.push(0);
    Ok(line)
}

/// Appends one argument using the Microsoft C runtime's backslash-and-quote rules, traversing
/// its borrowed UTF-16 units without an intermediate buffer.
fn append_argument(line: &mut Vec<u16>, argument: &OsStr, always_quote: bool) -> io::Result<()> {
    let units = argument.encode_wide();
    if units.clone().any(|unit| unit == 0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "command-line arguments cannot contain NUL characters",
        ));
    }
    let (quote, backslash) = (u16::from(b'"'), u16::from(b'\\'));
    let quoted = always_quote
        || argument.is_empty()
        || units
            .clone()
            .any(|unit| unit == u16::from(b' ') || unit == u16::from(b'\t'));
    if quoted {
        line.push(quote);
    }
    let mut backslashes = 0;
    for unit in units {
        if unit == backslash {
            backslashes += 1;
        } else {
            if unit == quote {
                line.extend(std::iter::repeat_n(backslash, backslashes + 1));
            }
            backslashes = 0;
        }
        line.push(unit);
    }
    if quoted {
        line.extend(std::iter::repeat_n(backslash, backslashes));
        line.push(quote);
    }
    Ok(())
}

#[cfg(test)]
mod tests;
