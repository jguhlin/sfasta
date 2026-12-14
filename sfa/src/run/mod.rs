mod archive;
mod mount;

use std::{
    env, fs, io,
    os::unix::{
        ffi::OsStrExt,
        fs::PermissionsExt,
        net::{UnixListener, UnixStream},
        process::{CommandExt, ExitStatusExt},
    },
    path::PathBuf,
    process::{Child, Command, ExitStatus},
    sync::{
        atomic::{AtomicUsize, Ordering},
        mpsc, Arc,
    },
    thread,
    time::{Duration, Instant},
};

use fuser::MountOption;
use signal_hook::{
    consts::{SIGINT, SIGTERM},
    flag, low_level,
};

use mount::Mount;

pub(super) fn run(explicit: Option<String>, command: Vec<String>) -> i32 {
    match launch(explicit, command) {
        Ok(status) => status,
        Err(error) => {
            eprintln!("sfa run: {error}");
            125
        }
    }
}

fn library_path(explicit: Option<String>) -> Result<PathBuf, String> {
    let chosen = explicit
        .map(PathBuf::from)
        .or_else(|| env::var_os("SFASTA_PRELOAD").map(PathBuf::from));
    let path = match chosen {
        Some(path) => path,
        None => env::current_exe()
            .map_err(|error| error.to_string())?
            .with_file_name("libsfasta_translator.so"),
    };
    let resolved = fs::canonicalize(&path).map_err(|error| {
        format!("translator {}: {error}. Place a matching libsfasta_translator.so beside sfa or use --preload", path.display())
    })?;
    if !resolved.is_file()
        || resolved.as_os_str().as_bytes().iter().any(|&byte| {
            byte.is_ascii_whitespace() || matches!(byte, b':' | b'$')
        })
    {
        return Err(format!(
            "invalid LD_PRELOAD library path {}",
            resolved.display()
        ));
    }
    // This library is explicitly selected by the user or shipped beside the CLI.
    unsafe {
        let library = libloading::os::unix::Library::open(
            Some(&resolved),
            libc::RTLD_NOW | libc::RTLD_LOCAL,
        )
        .map_err(|error| {
            format!("cannot load translator {}: {error}", resolved.display())
        })?;
        let version = library
            .get::<*const libc::c_int>(b"sfasta_translator_abi\0")
            .map_err(|_| {
                format!(
                    "translator {} lacks its ABI marker",
                    resolved.display()
                )
            })?;
        if **version != i32::from(mount::ABI) {
            return Err(format!(
                "translator {} has an incompatible ABI",
                resolved.display()
            ));
        }
    }
    Ok(resolved)
}

fn launch(
    explicit: Option<String>,
    command: Vec<String>,
) -> Result<i32, String> {
    let (executable, args) =
        command.split_first().ok_or("expected a command")?;
    let library = library_path(explicit)?;
    let signals = Signals::install()
        .map_err(|error| format!("install signal handlers: {error}"))?;
    let scope = tempfile::Builder::new()
        .prefix("sfa-run-")
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in("/tmp")
        .map_err(|error| format!("create private mount directory: {error}"))?;
    let socket_path = scope.path().join("broker");
    let mount_path = scope.path().join("files");
    fs::create_dir(&mount_path)
        .map_err(|error| format!("create mount point: {error}"))?;
    let listener = UnixListener::bind(&socket_path)
        .map_err(|error| format!("create mount broker: {error}"))?;
    let mount = Mount::new();
    let filesystem = fuser::spawn_mount2(
        mount.clone(),
        &mount_path,
        &[
            MountOption::RO,
            MountOption::NoDev,
            MountOption::NoExec,
            MountOption::NoSuid,
            MountOption::DefaultPermissions,
            MountOption::FSName("sfasta".into()),
        ],
    )
    .map_err(|error| {
        format!(
            "mount FUSE filesystem: {error}. Check /dev/fuse and fusermount3"
        )
    })?;

    let broker = mount.clone();
    let (hello, answers) = mpsc::channel();
    let worker = thread::spawn(move || broker.serve(listener, hello));
    let result = (|| {
        let interrupted = signals.received();
        if interrupted != 0 {
            return Ok(128 + interrupted);
        }
        let mut preload = library.into_os_string();
        if let Some(existing) =
            env::var_os("LD_PRELOAD").filter(|value| !value.is_empty())
        {
            preload.push(":");
            preload.push(existing);
        }
        let mut command = Command::new(executable);
        command
            .args(args)
            .env("LD_PRELOAD", preload)
            .env("SFASTA_RUN_SOCKET", &socket_path)
            .env("SFASTA_RUN_MOUNT", &mount_path);

        // Leave interactive commands in the foreground terminal's process group.
        let separate_group = unsafe { libc::isatty(libc::STDIN_FILENO) } == 0;
        if separate_group {
            command.process_group(0);
        }
        let mut child = command
            .spawn()
            .map_err(|error| format!("execute {executable}: {error}"))?;
        let result =
            supervise(&mut child, separate_group, &answers, &signals, &mount);
        if result.is_err() {
            signal_child(&child, separate_group, libc::SIGKILL);
            let _ = child.wait();
        }
        result
    })();
    mount.cancelled.store(true, Ordering::Relaxed);
    let _ = UnixStream::connect(&socket_path);
    let mounted =
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            filesystem.join()
        }));
    worker
        .join()
        .map_err(|_| "mount broker stopped unexpectedly")?;
    mounted.map_err(|_| "FUSE filesystem stopped unexpectedly")?;
    scope
        .close()
        .map_err(|error| format!("remove private mount directory: {error}"))?;
    result
}

fn supervise(
    child: &mut Child,
    group: bool,
    hello: &mpsc::Receiver<u32>,
    signals: &Signals,
    mount: &Mount,
) -> Result<i32, String> {
    let started = Instant::now();
    let mut acknowledged = false;
    let mut cancellation = None;
    loop {
        let signal = signals.received();
        if signal != 0 && cancellation.is_none() {
            mount.cancelled.store(true, Ordering::Relaxed);
            signal_child(child, group, signal);
            cancellation = Some((signal, Instant::now()));
        }
        let state = child
            .try_wait()
            .map_err(|error| format!("wait for command: {error}"))?;
        acknowledged |= hello.try_iter().any(|pid| pid == child.id());
        if let Some(status) = state {
            if let Some((signal, _)) = cancellation {
                return Ok(128 + signal);
            }
            if !acknowledged {
                return Err("command exited without loading the translator; use a dynamically linked Linux/glibc command".into());
            }
            let code = status_code(status);
            if let Some(error) = mount.failure() {
                eprintln!("sfa run: {error}");
                if code == 0 {
                    return Ok(125);
                }
            }
            return Ok(code);
        }
        if let Some((_, since)) = cancellation {
            if since.elapsed() >= Duration::from_secs(2) {
                signal_child(child, group, libc::SIGKILL);
            }
        } else if !acknowledged && started.elapsed() >= Duration::from_secs(10)
        {
            return Err(
                "translator did not acknowledge loading within 10 seconds"
                    .into(),
            );
        }
        thread::sleep(Duration::from_millis(5));
    }
}

fn signal_child(child: &Child, group: bool, signal: libc::c_int) {
    let pid = child.id() as libc::pid_t;
    unsafe { libc::kill(if group { -pid } else { pid }, signal) };
}

fn status_code(status: ExitStatus) -> i32 {
    status
        .code()
        .or_else(|| status.signal().map(|signal| 128 + signal))
        .unwrap_or(125)
}

struct Signals {
    received: Arc<AtomicUsize>,
    ids: Vec<signal_hook::SigId>,
}

impl Signals {
    fn install() -> io::Result<Self> {
        let mut signals = Self {
            received: Arc::default(),
            ids: Vec::new(),
        };
        for signal in [SIGINT, SIGTERM] {
            signals.ids.push(flag::register_usize(
                signal,
                Arc::clone(&signals.received),
                signal as usize,
            )?);
        }
        Ok(signals)
    }

    fn received(&self) -> libc::c_int {
        self.received.load(Ordering::Relaxed) as libc::c_int
    }
}

impl Drop for Signals {
    fn drop(&mut self) {
        for id in self.ids.drain(..) {
            low_level::unregister(id);
        }
    }
}
