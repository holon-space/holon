//! Which programs can still write into a file that Holon took off its path.
//! Nobody can open it anew, so the answer "nobody" stays true.
//!
//! Limits: a handle that a program gave to another one, and on macOS a file
//! that is mapped into memory after its close, and programs of root.

use std::path::Path;

pub(crate) enum Writers {
    Nobody,
    /// Their names, as far as the system says them.
    Programs(Vec<String>),
    /// The system does not say it.
    NotKnown,
}

#[cfg(any(target_os = "linux", target_os = "android"))]
pub(crate) use linux::OpenFiles;
#[cfg(target_os = "macos")]
pub(crate) use mac::OpenFiles;

/// The system refuses a file, whoever has it open, whose metadata the asking
/// process may not read.
#[cfg(any(target_os = "macos", test))]
fn is_hidden(e: &std::io::Error) -> bool {
    e.raw_os_error() == Some(libc::EPERM)
}

/// The open files of one program and how many of them are hidden. `None`: what
/// it has open is not known. The system can also refuse a whole program, with
/// the same error, so one answer for a file must show that it did not.
#[cfg(any(target_os = "macos", test))]
fn known_files<T>(answers: Vec<std::io::Result<T>>) -> Option<(Vec<T>, usize)> {
    let mut files = Vec::new();
    let mut hidden = 0;
    for answer in answers {
        match answer {
            Ok(file) => files.push(file),
            Err(e) if is_hidden(&e) => hidden += 1,
            Err(e) => {
                tracing::debug!("an open file of a program is not known: {e}");
                return None;
            }
        }
    }
    let refused = planted_faults::fault!(
        "holon-file-sync-ports::a-refused-program-is-passed-over",
        hidden > 0 && files.is_empty(),
        false
    );
    (!refused).then_some((files, hidden))
}

#[cfg(any(target_os = "linux", target_os = "android"))]
mod linux {
    use std::fs::File;
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::MetadataExt;

    use super::Path;
    use super::Writers;

    /// The `libc` crate has it only for some targets.
    const F_SETSIG: libc::c_int = 10;

    #[derive(Default)]
    pub(crate) struct OpenFiles {}

    impl OpenFiles {
        pub(crate) fn file_came_off(&self) {}

        /// The kernel refuses a read lease while any program has the file open
        /// to write, and gives it beside readers.
        pub(crate) fn writers(&self, path: &Path) -> std::io::Result<Writers> {
            let lease = planted_faults::fault!(
                "holon-file-sync-ports::a-reader-counts-as-a-writer",
                libc::c_int::from(libc::F_RDLCK),
                libc::c_int::from(libc::F_WRLCK)
            );
            let file = crate::disk::open_slot(path)?;
            let call = |what, value: libc::c_int| {
                // SAFETY: an open descriptor and a number.
                match unsafe { libc::fcntl(file.as_raw_fd(), what, value) } {
                    -1 => Err(std::io::Error::last_os_error()),
                    _ => Ok(()),
                }
            };
            // The signal of a lease that another program breaks ends the
            // process when it is the one that the kernel takes by default.
            call(F_SETSIG, libc::SIGURG)?;
            match call(libc::F_SETLEASE, lease) {
                Ok(()) => {
                    call(libc::F_SETLEASE, libc::c_int::from(libc::F_UNLCK))?;
                    Ok(Writers::Nobody)
                }
                Err(e) if e.raw_os_error() == Some(libc::EAGAIN) => {
                    let names = names(&file)?;
                    Ok(match names.is_empty() && is_on_a_server(&file)? {
                        true => Writers::NotKnown,
                        false => Writers::Programs(names),
                    })
                }
                Err(e) => {
                    tracing::debug!("no lease on {}: {e}", path.display());
                    Ok(Writers::NotKnown)
                }
            }
        }
    }

    /// NFS and SMB give a lease only when the server promised to tell each
    /// change, so they also refuse one for a file that nobody has open.
    fn is_on_a_server(file: &File) -> std::io::Result<bool> {
        const SERVERS: [u32; 3] = [0x6969, 0xFF53_4D42, 0xFE53_4D42];
        // SAFETY: numbers only, for which zero is a value.
        let mut disk: libc::statfs = unsafe { std::mem::zeroed() };
        // SAFETY: an open descriptor and a place for the answer.
        match unsafe { libc::fstatfs(file.as_raw_fd(), &raw mut disk) } {
            0 => Ok(SERVERS.contains(&(disk.f_type as u32))),
            _ => Err(std::io::Error::last_os_error()),
        }
    }

    /// Only the programs whose files Holon may look at.
    fn names(file: &File) -> std::io::Result<Vec<String>> {
        let meta = file.metadata()?;
        let (dev, ino) = (meta.dev(), meta.ino());
        let writes = |handle: &std::fs::DirEntry| {
            let at = handle.path();
            let same = std::fs::metadata(&at).is_ok_and(|m| (m.dev(), m.ino()) == (dev, ino));
            let info = at.to_string_lossy().replace("/fd/", "/fdinfo/");
            same && std::fs::read_to_string(info).is_ok_and(|info| {
                let flags = info.lines().find_map(|line| line.strip_prefix("flags:"));
                let flags = flags.expect("each fdinfo of Linux has flags");
                let flags =
                    i32::from_str_radix(flags.trim(), 8).expect("Linux writes flags in octal");
                flags & libc::O_ACCMODE != libc::O_RDONLY
            })
        };
        let mut names = Vec::new();
        for process in std::fs::read_dir("/proc")? {
            let process = process?.path();
            // No process, one that ended, or one of another user.
            let Ok(handles) = std::fs::read_dir(process.join("fd")) else {
                continue;
            };
            if handles.flatten().any(|handle| writes(&handle))
                && let Ok(name) = std::fs::read_to_string(process.join("comm"))
            {
                names.push(name.trim_end().to_string());
            }
        }
        names.sort();
        names.dedup();
        Ok(names)
    }
}

#[cfg(target_os = "macos")]
mod mac {
    use std::collections::HashMap;
    use std::collections::HashSet;
    use std::ffi::c_int;
    use std::ffi::c_void;
    use std::io::ErrorKind;
    use std::mem::size_of;
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::DirEntryExt;
    use std::os::unix::fs::MetadataExt;
    use std::path::PathBuf;
    use std::sync::Mutex;
    use std::sync::PoisonError;
    use std::time::Duration;

    use holon_api::Clock;
    use holon_api::Mono;
    use holon_api::SystemClock;

    use super::Path;
    use super::Writers;
    use super::is_hidden;
    use super::known_files;

    /// One look at the programs serves the removals of a round.
    const LOOK_LASTS: Duration = Duration::from_secs(1);

    #[derive(Default)]
    pub(crate) struct OpenFiles(Mutex<Option<Look>>);

    struct Look {
        began: Mono,
        folder: PathBuf,
        /// The files that were in the folder before the look, by their inode,
        /// each with the programs that can write into it.
        files: HashMap<u64, Vec<String>>,
        /// Each program of this user was read.
        whole: bool,
    }

    impl OpenFiles {
        /// A program can have opened this file after the last look, while it
        /// was a page.
        pub(crate) fn file_came_off(&self) {
            *self.0.lock().unwrap_or_else(PoisonError::into_inner) = None;
        }

        pub(crate) fn writers(&self, path: &Path) -> std::io::Result<Writers> {
            let file = crate::disk::open_slot(path)?;
            let meta = file.metadata()?;
            let folder = path.parent().expect("a slot has a folder");
            let mut last = self.0.lock().unwrap_or_else(PoisonError::into_inner);
            let serves = last.as_ref().is_some_and(|look| {
                SystemClock.now().since_origin() < look.began.since_origin() + LOOK_LASTS
                    && look.folder == folder
                    && look.files.contains_key(&meta.ino())
            });
            if !serves {
                *last = Some(look(folder)?);
            }
            let look = last.as_ref().expect("made just now");
            let Some(programs) = look.files.get(&meta.ino()) else {
                return Err(ErrorKind::NotFound.into());
            };
            if !programs.is_empty() {
                return Ok(Writers::Programs(programs.clone()));
            }
            // The look passes over the files that the system hides.
            let own = c_int::try_from(std::process::id()).expect("a process number");
            let hidden = match open_file(own, file.as_raw_fd()) {
                Ok(_) => false,
                Err(e) if is_hidden(&e) => true,
                Err(e) => return Err(e),
            };
            if planted_faults::fault!(
                "holon-file-sync-ports::a-hidden-old-file-is-passed-over",
                hidden,
                false
            ) {
                return Ok(Writers::NotKnown);
            }
            let others = planted_faults::fault!(
                "holon-file-sync-ports::the-rights-of-others-are-not-asked",
                others_can_write(path, &meta)?,
                false
            );
            Ok(match look.whole && !others {
                true => Writers::Nobody,
                false => Writers::NotKnown,
            })
        }
    }

    fn look(folder: &Path) -> std::io::Result<Look> {
        let began = SystemClock.now();
        let dev = std::fs::metadata(folder)?.dev();
        let mut files = HashMap::new();
        for entry in std::fs::read_dir(folder)? {
            files.insert(entry?.ino(), Vec::new());
        }
        let mut whole = true;
        let mut hidden = 0;
        let mut read = HashSet::new();
        // A program can start another one during the look and give it a file.
        loop {
            let new: Vec<c_int> = processes()?
                .into_iter()
                .filter(|pid| read.insert(*pid))
                .collect();
            if new.is_empty() {
                break;
            }
            for pid in new {
                let Some(open) = open_to_write(pid, &mut hidden) else {
                    whole = false;
                    continue;
                };
                for file in open {
                    if u64::from(file.vst_dev) == dev
                        && let Some(programs) = files.get_mut(&file.vst_ino)
                    {
                        programs.extend(name(pid));
                        programs.dedup();
                    }
                }
            }
        }
        if hidden > 0 {
            tracing::debug!("the system hides {hidden} open files of other programs");
        }
        Ok(Look {
            began,
            folder: folder.to_path_buf(),
            files,
            whole,
        })
    }

    /// Fills a list whose length is only known after the call.
    fn list<T: Copy>(fill: impl Fn(*mut c_void, c_int) -> c_int) -> std::io::Result<Vec<T>> {
        let mut room = 256;
        loop {
            let mut items: Vec<T> = Vec::with_capacity(room);
            let bytes = c_int::try_from(room * size_of::<T>()).expect("a short list");
            // SAFETY: the errno of this thread.
            unsafe { *libc::__error() = 0 };
            let got = fill(items.as_mut_ptr().cast(), bytes);
            let error = std::io::Error::last_os_error();
            if got <= 0 && error.raw_os_error() != Some(0) {
                return Err(error);
            }
            let filled = usize::try_from(got).expect("no error") / size_of::<T>();
            if filled < room {
                // SAFETY: the kernel filled so many items.
                unsafe { items.set_len(filled) };
                return Ok(items);
            }
            room *= 4;
        }
    }

    /// Those of this user.
    fn processes() -> std::io::Result<Vec<c_int>> {
        const PROC_UID_ONLY: u32 = 4;
        // SAFETY: the buffer has the length that is given with it.
        list(|at, bytes| unsafe { libc::proc_listpids(PROC_UID_ONLY, libc::geteuid(), at, bytes) })
    }

    /// `vnode_fdinfo` of `sys/proc_info.h`.
    #[repr(C)]
    struct OpenFile {
        flags: u32,
        status: u32,
        offset: i64,
        kind: i32,
        guard: u32,
        vnode: libc::vnode_info,
    }

    fn open_file(pid: c_int, handle: c_int) -> std::io::Result<OpenFile> {
        const PROC_PIDFDVNODEINFO: c_int = 1;
        // SAFETY: numbers only, for which zero is a value.
        let mut file: OpenFile = unsafe { std::mem::zeroed() };
        let size = size_of::<OpenFile>() as c_int;
        // SAFETY: the buffer has the length that is given with it.
        let got = unsafe {
            libc::proc_pidfdinfo(
                pid,
                handle,
                PROC_PIDFDVNODEINFO,
                (&raw mut file).cast(),
                size,
            )
        };
        match got == size {
            true => Ok(file),
            false => Err(std::io::Error::last_os_error()),
        }
    }

    /// The files that the process can write into, without the hidden ones.
    /// `None`: it cannot be read.
    fn open_to_write(pid: c_int, hidden: &mut usize) -> Option<Vec<libc::vinfo_stat>> {
        const FWRITE: u32 = 2;
        let is_file = |h: &libc::proc_fdinfo| h.proc_fdtype == libc::PROX_FDTYPE_VNODE as u32;
        let handles = || -> Option<Vec<libc::proc_fdinfo>> {
            // SAFETY: the buffer has the length that is given with it.
            let all = list::<libc::proc_fdinfo>(|at, bytes| unsafe {
                libc::proc_pidinfo(pid, libc::PROC_PIDLISTFDS, 0, at, bytes)
            });
            match all {
                Ok(all) => Some(all),
                // The process ended.
                Err(e) if e.raw_os_error() == Some(libc::ESRCH) => Some(Vec::new()),
                Err(e) => {
                    tracing::debug!("the open files of process {pid} are not known: {e}");
                    None
                }
            }
        };
        let mut answers = Vec::new();
        let mut not_read = Vec::new();
        for handle in handles()? {
            let answer = if is_file(&handle) {
                open_file(pid, handle.proc_fd)
            } else {
                planted_faults::fault!(
                    "holon-file-sync-ports::a-pipe-counts-as-an-answer",
                    continue,
                    // SAFETY: numbers only, for which zero is a value.
                    Ok(unsafe { std::mem::zeroed() })
                )
            };
            match answer {
                Err(e) if !is_hidden(&e) => not_read.push(handle.proc_fd),
                answer => answers.push(answer),
            }
        }
        if !not_read.is_empty() {
            // Most of them were closed since the list was made.
            let still = handles()?.into_iter().filter(is_file);
            let still = still.filter(|h| not_read.contains(&h.proc_fd));
            answers.extend(still.map(|h| open_file(pid, h.proc_fd)));
        }
        let Some((mut open, refused)) = known_files(answers) else {
            tracing::debug!("the open files of process {pid} are not known");
            return None;
        };
        *hidden += refused;
        open.retain(|file| {
            planted_faults::fault!(
                "holon-file-sync-ports::a-reader-counts-as-a-writer",
                file.flags & FWRITE != 0,
                true
            )
        });
        Some(open.into_iter().map(|file| file.vnode.vi_stat).collect())
    }

    fn name(pid: c_int) -> Option<String> {
        let mut text = [0_u8; 256];
        // SAFETY: the buffer has the length that is given with it.
        let got = unsafe { libc::proc_name(pid, text.as_mut_ptr().cast(), text.len() as u32) };
        if got <= 0 {
            return None;
        }
        let got = usize::try_from(got).expect("positive");
        Some(String::from_utf8_lossy(&text[..got]).into_owned())
    }

    /// A program of another user is in no list, so nobody can say what it has
    /// open.
    fn others_can_write(path: &Path, meta: &std::fs::Metadata) -> std::io::Result<bool> {
        // SAFETY: no argument.
        let own = meta.uid() == unsafe { libc::geteuid() };
        Ok(!own || meta.mode() & 0o022 != 0 || list_gives_write(path)?)
    }

    type Acl = *mut c_void;
    type Entry = *mut c_void;

    unsafe extern "C" {
        fn acl_get_link_np(path: *const libc::c_char, kind: c_int) -> Acl;
        fn acl_get_entry(acl: Acl, which: c_int, entry: *mut Entry) -> c_int;
        fn acl_get_tag_type(entry: Entry, tag: *mut c_int) -> c_int;
        fn acl_get_permset_mask_np(entry: Entry, mask: *mut u64) -> c_int;
        fn acl_free(acl: *mut c_void) -> c_int;
    }

    /// An entry of the access list gives somebody the right to write.
    fn list_gives_write(path: &Path) -> std::io::Result<bool> {
        const ACL_TYPE_EXTENDED: c_int = 0x100;
        const ACL_FIRST_ENTRY: c_int = 0;
        const ACL_NEXT_ENTRY: c_int = -1;
        const ACL_EXTENDED_ALLOW: c_int = 1;
        const WRITE_OR_APPEND: u64 = 1 << 2 | 1 << 5;
        let path = crate::disk::path_cstring(path)?;
        // SAFETY: a NUL-terminated path.
        let acl = unsafe { acl_get_link_np(path.as_ptr(), ACL_TYPE_EXTENDED) };
        if acl.is_null() {
            let e = std::io::Error::last_os_error();
            return if e.kind() == ErrorKind::NotFound {
                Ok(false)
            } else {
                Err(e)
            };
        }
        let mut gives = false;
        let mut which = ACL_FIRST_ENTRY;
        let mut entry: Entry = std::ptr::null_mut();
        // SAFETY: `acl` is a list until `acl_free`, and `entry` is one of it
        // after each call that gives 0.
        unsafe {
            while acl_get_entry(acl, which, &mut entry) == 0 {
                which = ACL_NEXT_ENTRY;
                let (mut tag, mut mask) = (0, 0);
                // What cannot be read counts as a right.
                gives |= acl_get_tag_type(entry, &mut tag) != 0
                    || acl_get_permset_mask_np(entry, &mut mask) != 0
                    || tag == ACL_EXTENDED_ALLOW && mask & WRITE_OR_APPEND != 0;
            }
            acl_free(acl);
        }
        Ok(gives)
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::known_files;

    #[derive(Debug, Clone, Copy, PartialEq)]
    enum Answer {
        File(u8),
        Refused,
        Failed(i32),
    }
    use Answer::*;

    fn answer() -> impl Strategy<Value = Answer> {
        let other = prop::sample::select(vec![libc::EBADF, libc::ESRCH, libc::EACCES, libc::EIO]);
        prop_oneof![
            3 => any::<u8>().prop_map(File),
            3 => Just(Refused),
            1 => other.prop_map(Failed),
        ]
    }

    fn judge(answers: &[Answer]) {
        let given = answers.iter().map(|answer| match *answer {
            File(n) => Ok(n),
            Refused => Err(std::io::Error::from_raw_os_error(libc::EPERM)),
            Failed(code) => Err(std::io::Error::from_raw_os_error(code)),
        });
        let said = known_files(given.collect());
        let count = |which: fn(&Answer) -> bool| answers.iter().filter(|a| which(a)).count();
        let refused = count(|a| *a == Refused);
        if count(|a| matches!(a, Failed(_))) > 0 {
            assert_eq!(said, None, "a failed answer was passed over: {answers:?}");
        } else if refused > 0 && refused == answers.len() {
            assert_eq!(
                said, None,
                "a program with refusals only was passed over: {answers:?}"
            );
        } else {
            let (files, hidden) = said.expect("a program that answered is not known");
            let files: Vec<Answer> = files.into_iter().map(File).collect();
            let mut given = answers.to_vec();
            given.retain(|a| *a != Refused);
            assert_eq!(files, given);
            assert_eq!(hidden, refused);
        }
    }

    /// Assures: a program that the system refuses as a whole is not taken for
    /// one that writes nothing, and beside one answer a refusal hides only its
    /// own file.
    #[test]
    fn a_program_with_refusals_only_is_not_known() {
        for fixed in [
            &[][..],
            &[Refused],
            &[Refused, File(1)],
            &[Refused, Failed(libc::EBADF)],
        ] {
            judge(fixed);
        }
        proptest!(|(answers in prop::collection::vec(answer(), 0..6))| judge(&answers));
    }
}
