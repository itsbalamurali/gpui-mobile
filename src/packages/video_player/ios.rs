use super::VideoInfo;
use crate::ios::cg_types::ObjcCGSize;
use crate::ios::cm_types::CMTime;
use objc2::runtime::AnyObject;
use objc2::{class, msg_send};
use std::collections::HashMap;
use std::sync::Mutex;

/// Global storage for AVPlayer instances keyed by player ID.
static PLAYERS: Mutex<Option<HashMap<u32, PlayerEntry>>> = Mutex::new(None);

/// Next available player ID.
static NEXT_ID: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(1);

struct PlayerEntry {
    /// The AVPlayer instance (retained).
    player: *mut AnyObject,
    /// Whether looping is enabled.
    looping: bool,
}

// AVPlayer pointers are safe to send across threads when properly retained.
unsafe impl Send for PlayerEntry {}

fn with_players<T>(f: impl FnOnce(&mut HashMap<u32, PlayerEntry>) -> T) -> T {
    let mut guard = PLAYERS.lock().unwrap();
    let map = guard.get_or_insert_with(HashMap::new);
    f(map)
}

fn with_player<T>(
    id: u32,
    f: impl FnOnce(&mut PlayerEntry) -> Result<T, String>,
) -> Result<T, String> {
    with_players(|map| match map.get_mut(&id) {
        Some(entry) => f(entry),
        None => Err(format!("VideoPlayer {id} not found")),
    })
}

/// Create a new AVPlayer and return its ID.
pub fn create_player() -> Result<u32, String> {
    unsafe {
        let player: *mut AnyObject = msg_send![class!(AVPlayer), alloc];
        let player: *mut AnyObject = msg_send![player, init];
        if player.is_null() {
            return Err("Failed to create AVPlayer".into());
        }

        let id = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        with_players(|map| {
            map.insert(
                id,
                PlayerEntry {
                    player,
                    looping: false,
                },
            );
        });

        Ok(id)
    }
}

/// Get the raw AVPlayer pointer for a given player ID.
///
/// Used by the platform view system to create AVPlayerLayer.
pub fn get_player_ptr(id: u32) -> Option<*mut AnyObject> {
    with_players(|map| map.get(&id).map(|entry| entry.player))
}

pub fn set_url(id: u32, url: &str) -> Result<VideoInfo, String> {
    load(id, "VideoPlayer::set_url", || unsafe {
        let nsurl: *mut AnyObject = msg_send![class!(NSURL), URLWithString: make_nsstring(url)];
        if nsurl.is_null() {
            return Err("Invalid URL".into());
        }
        Ok(nsurl)
    })
}

pub fn set_file_path(id: u32, path: &str) -> Result<VideoInfo, String> {
    load(id, "VideoPlayer::set_file_path", || unsafe {
        let nsurl: *mut AnyObject = msg_send![class!(NSURL), fileURLWithPath: make_nsstring(path)];
        if nsurl.is_null() {
            return Err("Invalid file path".into());
        }
        Ok(nsurl)
    })
}

/// Put the item at `nsurl()` into player `id` and block until it is ready.
///
/// The wait polls an item status that AVFoundation updates on the main run
/// loop, so the main thread is refused. No lock is held during the wait, so
/// other threads keep using players; the player is retained for the load, so
/// a `dispose` meanwhile cannot free it. Its own autorelease pool drains
/// what the load autoreleases, also on a plain thread that has none.
fn load(
    id: u32,
    what: &str,
    nsurl: impl FnOnce() -> Result<*mut AnyObject, String>,
) -> Result<VideoInfo, String> {
    crate::ios::util::ensure_off_main_thread(what)?;
    let player: *mut AnyObject =
        with_player(id, |entry| Ok(unsafe { msg_send![entry.player, retain] }))?;
    let loaded = objc2::rc::autoreleasepool(|_| unsafe {
        let item: *mut AnyObject = msg_send![class!(AVPlayerItem), playerItemWithURL: nsurl()?];
        let _: () = msg_send![player, replaceCurrentItemWithPlayerItem: item];
        wait_for_item_ready(player, item)?;
        Ok(video_info(item))
    });
    unsafe {
        let _: () = msg_send![player, release];
    }
    loaded
}

pub fn play(id: u32) -> Result<(), String> {
    with_player(id, |entry| {
        unsafe {
            let _: () = msg_send![entry.player, play];
        }
        Ok(())
    })
}

pub fn pause(id: u32) -> Result<(), String> {
    with_player(id, |entry| {
        unsafe {
            let _: () = msg_send![entry.player, pause];
        }
        Ok(())
    })
}

pub fn seek(id: u32, position_ms: u64) -> Result<(), String> {
    with_player(id, |entry| {
        unsafe {
            let time = CMTime::from_millis(position_ms);
            let _: () = msg_send![entry.player, seekToTime: time];
        }
        Ok(())
    })
}

pub fn set_volume(id: u32, volume: f32) -> Result<(), String> {
    with_player(id, |entry| {
        unsafe {
            let _: () = msg_send![entry.player, setVolume: volume];
        }
        Ok(())
    })
}

pub fn set_speed(id: u32, speed: f32) -> Result<(), String> {
    with_player(id, |entry| {
        unsafe {
            let _: () = msg_send![entry.player, setRate: speed];
        }
        Ok(())
    })
}

pub fn set_looping(id: u32, looping: bool) -> Result<(), String> {
    with_player(id, |entry| {
        entry.looping = looping;
        // AVPlayer does not have a built-in loop property.
        // Looping is typically implemented via AVPlayerLooper or
        // NSNotification observation. For simplicity we set
        // actionAtItemEnd so the player pauses (NoAction keeps the
        // item loaded) and store the flag for the caller to poll.
        unsafe {
            // AVPlayerActionAtItemEnd: 0 = Advance, 1 = Pause, 2 = None
            let action: i64 = if looping { 2 } else { 1 };
            let _: () = msg_send![entry.player, setActionAtItemEnd: action];
        }
        Ok(())
    })
}

pub fn position(id: u32) -> Result<u64, String> {
    with_player(id, |entry| unsafe {
        let time: CMTime = msg_send![entry.player, currentTime];
        Ok(time.as_millis())
    })
}

pub fn duration(id: u32) -> Result<u64, String> {
    with_player(id, |entry| unsafe {
        let item: *mut AnyObject = msg_send![entry.player, currentItem];
        if item.is_null() {
            return Err("No current item".into());
        }
        let dur: CMTime = msg_send![item, duration];
        Ok(dur.as_millis())
    })
}

pub fn video_size(id: u32) -> Result<(u32, u32), String> {
    with_player(id, |entry| unsafe {
        let item: *mut AnyObject = msg_send![entry.player, currentItem];
        if item.is_null() {
            return Err("No current item".into());
        }
        let size: ObjcCGSize = msg_send![item, presentationSize];
        Ok((size.width as u32, size.height as u32))
    })
}

pub fn is_playing(id: u32) -> Result<bool, String> {
    with_player(id, |entry| unsafe {
        let rate: f32 = msg_send![entry.player, rate];
        Ok(rate > 0.0)
    })
}

pub fn dispose(id: u32) -> Result<(), String> {
    let entry = with_players(|map| map.remove(&id));
    if let Some(entry) = entry {
        unsafe {
            let _: () = msg_send![entry.player, pause];
            let _: () = msg_send![entry.player, release];
        }
    }
    Ok(())
}

// ── helpers ──────────────────────────────────────────────────────────────────

unsafe fn make_nsstring(s: &str) -> *mut AnyObject {
    crate::ios::util::nsstring(s)
}

/// Wait (up to 5 seconds) for `player`'s AVPlayerItem `item` to reach
/// ReadyToPlay status; give up at once when a later load replaces it.
unsafe fn wait_for_item_ready(player: *mut AnyObject, item: *mut AnyObject) -> Result<(), String> {
    // AVPlayerItemStatus: 0 = Unknown, 1 = ReadyToPlay, 2 = Failed
    for _ in 0..100 {
        let current: *mut AnyObject = msg_send![player, currentItem];
        if current != item {
            return Err("Replaced by a later load".into());
        }
        let status: i64 = msg_send![item, status];
        match status {
            1 => return Ok(()),
            2 => return Err("AVPlayerItem failed to load".into()),
            _ => std::thread::sleep(std::time::Duration::from_millis(50)),
        }
    }
    Err("Timed out waiting for AVPlayerItem to become ready".into())
}

/// Video info of a ready AVPlayerItem.
unsafe fn video_info(item: *mut AnyObject) -> VideoInfo {
    let dur: CMTime = msg_send![item, duration];
    let size: ObjcCGSize = msg_send![item, presentationSize];
    VideoInfo {
        duration_ms: dur.as_millis(),
        width: size.width as u32,
        height: size.height as u32,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    const VIDEO: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/screenshots/demo.mp4");

    /// Starts loading `VIDEO` into a new player on another thread and gives
    /// the load time to reach its readiness wait.
    fn start_load() -> (u32, std::thread::JoinHandle<Result<VideoInfo, String>>) {
        let id = create_player().unwrap();
        let load = std::thread::spawn(move || set_file_path(id, VIDEO));
        std::thread::sleep(Duration::from_millis(100));
        (id, load)
    }

    #[test]
    fn a_load_leaves_other_calls_free() {
        let (id, load) = start_load();
        let started = Instant::now();
        let _ = is_playing(id);
        let waited = started.elapsed();
        let _ = load.join().unwrap();
        assert!(
            waited < Duration::from_millis(500),
            "is_playing waited {waited:?}"
        );
    }

    #[test]
    fn a_load_replaced_by_a_later_one_ends_at_once() {
        let id = create_player().unwrap();
        let first = std::thread::spawn(move || {
            let result = set_url(id, "http://10.255.255.1/never.mp4");
            (result, Instant::now())
        });
        std::thread::sleep(Duration::from_millis(100));
        let replaced_at = Instant::now();
        let second = std::thread::spawn(move || set_file_path(id, VIDEO));
        let (result, ended_at) = first.join().unwrap();
        let _ = second.join().unwrap();
        let waited = ended_at.duration_since(replaced_at);
        assert!(
            waited < Duration::from_millis(500),
            "first load waited {waited:?}"
        );
        assert!(result.unwrap_err().contains("Replaced"));
    }

    #[test]
    fn dispose_during_a_load_is_prompt_and_safe() {
        let (id, load) = start_load();
        let started = Instant::now();
        dispose(id).unwrap();
        let waited = started.elapsed();
        let _ = load.join().unwrap();
        assert!(
            waited < Duration::from_millis(500),
            "dispose waited {waited:?}"
        );
    }
}
