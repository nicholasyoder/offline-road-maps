//! `crash.txt` beside `config.toml`: what a crash said, where in the program, and on which
//! version and GPU, for a user who only sees the window vanish (roadmap step 7.2). Release
//! builds abort on a panic, after the hook that writes this has run. The user's home folder
//! is left out of it.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// The GPU and the backend in use, once the window has them.
static GPU: OnceLock<String> = OnceLock::new();
static FILE: OnceLock<PathBuf> = OnceLock::new();

pub const NAME: &str = "crash.txt";
/// Past this size the file is started again.
const MAX: u64 = 64 * 1024;

pub fn set_gpu(adapter: &str) {
    let _ = GPU.set(adapter.to_owned());
}

/// Has every panic from now on written to `path`, besides what is done about it already.
pub fn install(path: PathBuf) {
    let _ = FILE.set(path);
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let thread = std::thread::current();
        let place = info
            .location()
            .map_or_else(|| "unknown".into(), |l| place(l.file(), l.line()));
        let what = info
            .payload_as_str()
            .unwrap_or("(a panic without a message)");
        note(what, &place, thread.name().unwrap_or("unnamed"));
        crate::session::crashed();
        previous(info);
    }));
}

/// Writes a crash, or another end the user did not ask for, to the file.
pub fn note(what: &str, place: &str, thread: &str) {
    let Some(path) = FILE.get() else { return };
    let gpu = GPU.get().map_or("not known yet", String::as_str);
    let home = ["HOME", "USERPROFILE"]
        .into_iter()
        .find_map(std::env::var_os)
        .map(PathBuf::from);
    let text = report(what, place, thread, gpu, home.as_deref());
    // Nothing more can be done if it cannot be written.
    let _ = append(path, &text);
}

fn report(what: &str, place: &str, thread: &str, gpu: &str, home: Option<&Path>) -> String {
    let text = format!(
        "Offline Road Maps {} ({} {})\nTime: {}\nMessage: {what}\nPlace: {place}\n\
         Thread: {thread}\nGPU: {gpu}\n\n",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS,
        std::env::consts::ARCH,
        jiff::Timestamp::now().strftime("%Y-%m-%d %H:%M:%S UTC"),
    );
    match home.and_then(Path::to_str).filter(|h| h.len() > 1) {
        Some(h) => text.replace(h, "~"),
        None => text,
    }
}

/// A place in the source, without the folders of the computer that built it.
fn place(file: &str, line: u32) -> String {
    let file = file.replace('\\', "/");
    let short = match file.split_once("/registry/src/") {
        // After the registry's own folder: "wgpu-29.0.1/src/lib.rs".
        Some((_, rest)) => rest.split_once('/').map_or(rest, |r| r.1),
        None => &file,
    };
    format!("{short}:{line}")
}

fn append(path: &Path, text: &str) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let long = std::fs::metadata(path).is_ok_and(|m| m.len() > MAX);
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .append(!long)
        .truncate(long)
        .open(path)?;
    f.write_all(text.as_bytes())?;
    f.sync_all()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_report_says_what_and_where_but_not_who() {
        let home = Path::new("/home/someone");
        let r = report(
            "could not open /home/someone/maps",
            &place("crates/app/src/app/mod.rs", 12),
            "main",
            "Some GPU (Vulkan)",
            Some(home),
        );
        assert!(r.contains("Message: could not open ~/maps\n"), "{r}");
        assert!(r.contains("Place: crates/app/src/app/mod.rs:12\n"));
        assert!(r.contains("GPU: Some GPU (Vulkan)\n") && !r.contains("someone"));
        let dep = "C:\\Users\\me\\.cargo\\registry\\src\\index.crates.io-1\\wgpu-29.0.1\\src\\a.rs";
        assert_eq!(
            place(&dep.replace("\\registry", "/registry"), 3),
            "wgpu-29.0.1/src/a.rs:3"
        );
    }

    #[test]
    fn reports_add_up_to_a_size() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x").join(NAME);
        append(&path, "one\n").unwrap();
        append(&path, "two\n").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "one\ntwo\n");
        append(&path, &"x".repeat(MAX as usize)).unwrap();
        append(&path, "new\n").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "new\n");
    }
}
