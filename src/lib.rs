pub mod browser_cookies;
pub mod clipboard;
pub mod dsc;
pub mod home;
pub mod links;
pub mod page_storage;
pub mod remote;
pub mod viewer_stream;

/// A session's virtual display when neither the server's `--width`/`--height`
/// nor `session_start`'s `width`/`height` give a size. A stdio server and a
/// `--listen` server have the same default (#984), and `kwin-viewer` started
/// by hand without a size assumes it.
pub const VIRTUAL_SCREEN_WIDTH: u32 = 1920;
pub const VIRTUAL_SCREEN_HEIGHT: u32 = 1080;

/// Name of the file a viewer writes in the session workdir naming the modifier
/// keys it currently holds down inside the session. `window_list` reads it so a
/// modifier the viewer left held can be seen and traced (#1006). Absent or empty
/// means none; the viewer removes it when it releases the last held key.
pub const VIEWER_HELD_FILE: &str = "viewer-held";

/// Monotonic and wall-clock nanoseconds for an input-log record, the pair the
/// session input log stamps every event with. `CLOCK_MONOTONIC` is system-wide,
/// so records a viewer appends sort against the server's own agent events and a
/// stuck modifier can be traced across both sources (#1006).
pub fn input_clock() -> std::io::Result<(u64, u64)> {
    let mut mono = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut mono) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    let ns = u64::try_from(mono.tv_sec).map_err(std::io::Error::other)? * 1_000_000_000
        + u64::try_from(mono.tv_nsec).map_err(std::io::Error::other)?;
    let wall = u64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(std::io::Error::other)?
            .as_nanos(),
    )
    .map_err(std::io::Error::other)?;
    Ok((ns, wall))
}
