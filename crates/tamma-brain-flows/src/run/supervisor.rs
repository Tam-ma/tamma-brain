//! The two processes between the runner and wrangler. Both are this program,
//! started again, so they need no shell and are the same on every system.
//!
//! [`SUPERVISE`] holds everything wrangler starts in one process group (a job
//! object on Windows) and waits for its stdin to close, which happens when the
//! runner ends, however it ends. Then it ends the group and deletes the run's
//! directory. [`COMMANDS`] is the first process in that group and calls wrangler.

use std::{
    ffi::OsString,
    fs,
    io::{BufRead, Read, Write},
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    time::{Duration, Instant},
};

/// `run <SUPERVISE> <wrangler words>`; not for people.
pub const SUPERVISE: &str = "local-supervisor";
pub const COMMANDS: &str = "local-commands";
/// What wrangler wrote.
pub const LOG: &str = "wrangler.log";
/// Appears if wrangler ends by itself.
pub const STOPPED: &str = "stopped";
/// Appears once wrangler has run, so it is installed.
pub const INSTALLED: &str = "installed";
/// Where wrangler keeps local state, in the run's directory.
pub const STATE: &str = "state";
/// The objects to store, one `<file> <bucket>/<key>` per line.
pub const OBJECTS: &str = "objects";

/// The supervisor of a new run: `runner`, a `tamma-brain-flows` program. The
/// CLI passes itself; in a test this process is the harness, so not that.
pub fn command_of(runner: &Path, wrangler: &[String]) -> Command {
    let mut c = Command::new(runner);
    c.args(["run", SUPERVISE]).args(wrangler);
    // Windows does not delete a directory someone is in.
    c.current_dir(std::env::temp_dir());
    apart(&mut c);
    c
}

/// Away from the terminal's group, so that Ctrl-C does not end it.
fn apart(c: &mut Command) {
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(c, 0);
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        std::os::windows::process::CommandExt::creation_flags(c, CREATE_NO_WINDOW);
    }
}

/// Run as one of the two, if `args` say so.
pub fn main(args: &[String]) -> Option<u8> {
    let (cmd, rest) = args.split_first()?;
    match cmd.as_str() {
        SUPERVISE => Some(u8::from(!supervise(rest))),
        COMMANDS => {
            commands(rest);
            Some(0)
        }
        _ => None,
    }
}

/// A resolved path without the `\\?\` Windows puts before it, which Node does
/// not take.
pub fn plain(p: PathBuf) -> PathBuf {
    let Some(rest) = p.to_str().and_then(|s| s.strip_prefix(r"\\?\")) else {
        return p;
    };
    match rest.strip_prefix(r"UNC\") {
        Some(share) => format!(r"\\{share}").into(),
        None => rest.into(),
    }
}

/// The run's directory, which only this process deletes.
fn own_dir() -> std::io::Result<PathBuf> {
    let mut b = tempfile::Builder::new();
    b.prefix("tamma-flow-runner-");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        b.permissions(fs::Permissions::from_mode(0o700));
    }
    let dir = plain(b.tempdir()?.keep().canonicalize()?);
    // npx on Windows wants `npm` to be there.
    for d in ["tmp/update-check", "home/Local", "home/Roaming/npm"] {
        fs::create_dir_all(dir.join(d))?;
    }
    // wrangler asks npm for a newer version when a command fails, unless it
    // asked in the last hour. This says it did, and found none newer.
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    let now = now.map_or(0, |d| d.as_millis());
    let asked = format!(r#"{{"lastUpdate":{now},"latest":"0.0.0"}}"#);
    fs::write(dir.join("tmp/update-check/wrangler-latest.json"), asked)?;
    Ok(dir)
}

/// Everything wrangler keeps for itself goes into `dir`, and it finds nothing
/// from outside: no sign-in and no npm settings.
fn at_home(c: &mut Command, dir: &Path) {
    let (home, tmp) = (dir.join("home"), dir.join("tmp"));
    for name in ["TMPDIR", "TEMP", "TMP"] {
        c.env(name, &tmp);
    }
    if cfg!(windows) {
        c.env("USERPROFILE", &home)
            .env("APPDATA", home.join("Roaming"))
            .env("LOCALAPPDATA", home.join("Local"));
    }
    c.current_dir(dir)
        .env("HOME", home)
        .env("CI", "1")
        .env("NO_COLOR", "1")
        .env("WRANGLER_SEND_METRICS", "false")
        .env("WRANGLER_HIDE_BANNER", "true")
        // Miniflare would fetch the `request.cf` data from Cloudflare at start
        // and wait for it offline; its built-in values do for local runs.
        .env("CLOUDFLARE_CF_FETCH_ENABLED", "false")
        .env("WRANGLER_LOG_PATH", dir.join("logs"));
}

/// Says the directory it made on stdout; the first line it gets back says that
/// the files are there. Whether the directory was deleted.
fn supervise(wrangler: &[String]) -> bool {
    #[cfg(unix)]
    rustix::process::umask(rustix::fs::Mode::from_raw_mode(0o077));
    let Ok(dir) = own_dir() else {
        return false;
    };
    // If nobody reads it, stdin has ended too.
    let _ = writeln!(std::io::stdout(), "{}", dir.display());
    let mut input = std::io::stdin().lock();
    let go = input.read_line(&mut String::new()).is_ok_and(|n| n > 0);
    let group = go.then(|| Group::start(&dir, wrangler));
    if let Some(Err(e)) = &group {
        let _ = fs::write(dir.join(LOG), format!("{e}\n"));
        let _ = fs::write(dir.join(STOPPED), "");
    }
    let mut buf = [0; 256];
    while input.read(&mut buf).is_ok_and(|n| n > 0) {}
    if let Some(Ok(g)) = group {
        g.end();
    }
    // What was just ended can still be writing, and on Windows a virus scanner
    // can hold a file for a while.
    let until = Instant::now() + Duration::from_secs(600);
    let mut pause = Duration::from_millis(20);
    while fs::remove_dir_all(&dir).is_err() && dir.exists() {
        if Instant::now() > until {
            return false;
        }
        std::thread::sleep(pause);
        pause = (pause * 2).min(Duration::from_secs(5));
    }
    true
}

/// [`COMMANDS`] and everything started from it.
struct Group {
    first: Child,
    #[cfg(windows)]
    job: win32job::Job,
}

impl Group {
    fn start(dir: &Path, wrangler: &[String]) -> Result<Self, String> {
        let text = |e: std::io::Error| e.to_string();
        #[cfg(windows)]
        let job = {
            let mut limits = win32job::ExtendedLimitInfo::new();
            limits.limit_kill_on_job_close();
            win32job::Job::create_with_limit_info(&limits).map_err(|e| e.to_string())?
        };
        let log = fs::File::create(dir.join(LOG)).map_err(text)?;
        let mut c = Command::new(std::env::current_exe().map_err(text)?);
        c.args(["run", COMMANDS])
            .args(wrangler)
            .stdin(Stdio::piped())
            .stdout(log.try_clone().map_err(text)?)
            .stderr(log);
        at_home(&mut c, dir);
        #[cfg(unix)]
        apart(&mut c);
        let first = c.spawn().map_err(text)?;
        let mut group = Self {
            first,
            #[cfg(windows)]
            job,
        };
        // It starts nothing before it gets its line, so nothing is outside.
        #[cfg(windows)]
        {
            use std::os::windows::io::AsRawHandle;
            let handle = group.first.as_raw_handle() as isize;
            if let Err(e) = group.job.assign_process(handle) {
                group.end();
                return Err(e.to_string());
            }
        }
        let told = match group.first.stdin.as_mut() {
            Some(i) => i.write_all(b"go\n"),
            None => Ok(()),
        };
        if let Err(e) = told {
            group.end();
            return Err(e.to_string());
        }
        Ok(group)
    }

    fn end(mut self) {
        // The first is not waited for before this, so its id is still its own.
        #[cfg(unix)]
        {
            use rustix::process::{kill_process_group, Pid, Signal};
            if let Some(pid) = i32::try_from(self.first.id()).ok().and_then(Pid::from_raw) {
                let _ = kill_process_group(pid, Signal::KILL);
            }
        }
        // Closing the job ends everything in it.
        #[cfg(windows)]
        drop(self.job);
        let _ = self.first.kill();
        let _ = self.first.wait();
    }
}

/// Store the objects one at a time, as two wranglers cannot open the same
/// local R2, and then serve.
fn commands(wrangler: &[String]) {
    let go = std::io::stdin().lock().read_line(&mut String::new());
    if !go.is_ok_and(|n| n > 0) {
        return;
    }
    if let Err(e) = store_and_serve(wrangler) {
        eprintln!("{e}");
    }
    let _ = fs::write(STOPPED, "");
}

fn store_and_serve(wrangler: &[String]) -> Result<(), String> {
    let list = fs::read_to_string(OBJECTS).map_err(|e| e.to_string())?;
    let mut first = npx_lock(wrangler);
    for line in list.lines() {
        let Some((file, target)) = line.split_once(' ') else {
            continue;
        };
        let put = ["r2", "object", "put", target, "--file", file];
        let status = call(wrangler, &put)?;
        if !status.success() {
            return Err(format!("wrangler r2 object put: {status}"));
        }
        fs::write(INSTALLED, "").map_err(|e| e.to_string())?;
        first = None;
    }
    drop(first);
    let ports = ["--port", "0", "--inspector-port", "0"];
    let dev = [&["dev", "--ip", "127.0.0.1"][..], &ports].concat();
    let status = call(wrangler, &dev)?;
    Err(format!("wrangler dev: {status}"))
}

fn call(wrangler: &[String], args: &[&str]) -> Result<ExitStatus, String> {
    let (name, words) = wrangler.split_first().ok_or("no wrangler command")?;
    Command::new(program(name))
        .args(words)
        .args(args)
        .args(["--local", "--persist-to", STATE])
        .args(["--config", "wrangler.json"])
        .stdin(Stdio::null())
        .status()
        .map_err(|e| format!("{name}: {e}"))
}

/// Runs side by side would install wrangler at once on an empty npm cache, and
/// one could start a binary another is still writing. So the first call of
/// each takes its turn. The system lets go of the lock if the process ends.
fn npx_lock(wrangler: &[String]) -> Option<fs::File> {
    let npx = Path::new(wrangler.first()?).file_stem()? == "npx";
    let cache = std::env::var_os("npm_config_cache");
    let cache = cache.or_else(|| std::env::var_os("NPM_CONFIG_CACHE"));
    let cache = cache.filter(|_| npx).map(PathBuf::from)?;
    fs::create_dir_all(&cache).ok()?;
    let mut o = fs::OpenOptions::new();
    let o = o.create(true).truncate(false).write(true);
    let file = o.open(cache.join("tamma-flow-runner.lock")).ok()?;
    file.lock().ok()?;
    Some(file)
}

/// The program `name` stands for. On Windows `npx` is `npx.cmd`, which the
/// system does not find by itself.
fn program(name: &str) -> OsString {
    if !cfg!(windows) {
        return name.into();
    }
    let path = std::env::var_os("PATH").unwrap_or_default();
    let dirs: Vec<PathBuf> = match Path::new(name).components().count() {
        1 => std::env::split_paths(&path).collect(),
        _ => vec![PathBuf::new()],
    };
    find(name, &dirs).map_or_else(|| name.into(), PathBuf::into_os_string)
}

/// `name` as it is if it has an ending Windows can start, else with one. The
/// file without any, which npm also installs, is a shell script.
fn find(name: &str, dirs: &[PathBuf]) -> Option<PathBuf> {
    const ENDINGS: [&str; 4] = [".com", ".exe", ".cmd", ".bat"];
    let lower = name.to_ascii_lowercase();
    let whole = ENDINGS.iter().any(|e| lower.ends_with(e));
    let endings = if whole { &[""][..] } else { &ENDINGS[..] };
    let mut files = dirs
        .iter()
        .flat_map(|d| endings.iter().map(move |e| d.join(format!("{name}{e}"))));
    files.find(|f| f.is_file())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_program_is_found_by_its_ending() {
        let tmp = tempfile::tempdir().expect("dir");
        let dirs = [tmp.path().join("a"), tmp.path().join("b")];
        for f in ["a/npx", "b/npx", "b/npx.cmd", "b/node.exe"] {
            let f = tmp.path().join(f);
            fs::create_dir_all(f.parent().expect("dir")).expect("dir");
            fs::write(f, "").expect("write");
        }
        assert_eq!(find("npx", &dirs), Some(dirs[1].join("npx.cmd")));
        assert_eq!(find("npx.cmd", &dirs), Some(dirs[1].join("npx.cmd")));
        assert_eq!(find("node", &dirs), Some(dirs[1].join("node.exe")));
        assert_eq!(find("bunx", &dirs), None);
    }
}
