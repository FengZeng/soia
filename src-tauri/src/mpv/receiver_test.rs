use super::ffi::*;
use std::ffi::{c_void, CStr, CString};
use std::time::{Duration, Instant};

struct Headless(*mut c_void);

impl Drop for Headless {
    fn drop(&mut self) { unsafe { mpv_terminate_destroy(self.0) } }
}

impl Headless {
    fn new() -> Self {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        ensure_numeric_locale_for_mpv();
        unsafe {
            let ctx = mpv_create();
            assert!(!ctx.is_null());
            let player = Self(ctx);
            for (key, value) in [("config", "no"), ("load-scripts", "no"), ("osc", "no"), ("ytdl", "no"), ("vo", "null"), ("ao", "null"), ("idle", "yes"),
                ("terminal", "yes"), ("msg-level", "all=warn")] {
                assert!(mpv_set_option_string(ctx, CString::new(key).unwrap().as_ptr(), CString::new(value).unwrap().as_ptr()) >= 0);
            }
            assert!(mpv_initialize(ctx) >= 0);
            player
        }
    }

    fn command(&self, args: &[&str]) {
        let strings = args.iter().map(|a| CString::new(*a).unwrap()).collect::<Vec<_>>();
        let mut refs = strings.iter().map(|s| s.as_ptr()).collect::<Vec<_>>();
        refs.push(std::ptr::null());
        assert_eq!(unsafe { mpv_command(self.0, refs.as_ptr()) }, 0);
    }

    fn property(&self, key: &str) -> String {
        unsafe {
            let value = mpv_get_property_string(self.0, CString::new(key).unwrap().as_ptr());
            if value.is_null() { return String::new(); }
            let text = CStr::from_ptr(value).to_string_lossy().into_owned();
            mpv_free(value.cast());
            text
        }
    }

    fn wait(&self, predicate: impl Fn() -> bool) {
        self.wait_for(Duration::from_secs(8), predicate);
    }

    fn wait_for(&self, timeout: Duration, predicate: impl Fn() -> bool) {
        let deadline = Instant::now() + timeout;
        while !predicate() {
            assert!(Instant::now() < deadline, "playback timed out");
            if let Some(event) = unsafe { mpv_wait_event(self.0, 0.05).as_ref() } {
                if matches!(event.event_id, mpv_event_id::MPV_EVENT_END_FILE) {
                    panic!("playback ended unexpectedly");
                }
            }
        }
    }
}

pub(crate) fn check_audio_video(url: &str) {
    let player = Headless::new();
    player.command(&["loadfile", url, "replace"]);
    player.wait_for(Duration::from_secs(35), || {
        player.property("time-pos").parse::<f64>().is_ok_and(|position| position >= 1.0)
            && !player.property("audio-codec-name").is_empty()
            && !player.property("video-params/w").is_empty()
    });
    println!("mpv video={}x{} audio={}", player.property("video-params/w"),
        player.property("video-params/h"), player.property("audio-codec-name"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires ffmpeg with libx264 and AAC encoders"]
async fn cast_receiver_plays_mp4_audio_hls_and_http_flv_through_scoped_relay() {
    let directory = tempfile::tempdir().unwrap();
    let generate = |args: &[&str]| {
        assert!(std::process::Command::new("ffmpeg").env_remove("DYLD_LIBRARY_PATH").current_dir(directory.path())
            .args(["-v", "error", "-nostdin"]).args(args).status().unwrap().success());
    };
    generate(&["-f", "lavfi", "-i", "testsrc2=s=160x90:r=12", "-f", "lavfi", "-i", "sine=frequency=440",
        "-t", "8", "-codec:v", "libx264", "-g", "12", "-codec:a", "aac", "-movflags", "+faststart", "clip.mp4"]);
    generate(&["-i", "clip.mp4", "-vn", "-codec:a", "copy", "audio.m4a"]);
    generate(&["-i", "clip.mp4", "-codec", "copy", "-hls_time", "2", "-hls_list_size", "0", "playlist.m3u8"]);
    generate(&["-i", "clip.mp4", "-codec", "copy", "-flvflags", "no_duration_filesize", "live.flv"]);
    for (name, interrupt_at) in [
        ("clip.mp4", None), ("clip.mp4", Some(4096)), ("audio.m4a", None),
        ("playlist.m3u8", None), ("live.flv", None),
    ] {
        let (url, _relay) = crate::cast_receiver::fixture_relay(directory.path().to_owned(), name, interrupt_at);
        let player = Headless::new();
        let options = crate::cast_receiver::load_options(&url).join(",");
        player.command(&["loadfile", &url, "replace", "0", &options]);
        let time = || player.property("time-pos").parse::<f64>().unwrap_or(-1.0);
        player.wait(|| time() > 0.15);
        assert!(!player.property("audio-codec-name").is_empty());
        assert_eq!(player.property("video-params/w") == "160", name != "audio.m4a", "{name}");
        player.command(&["set", "pause", "yes"]);
        player.command(&["set", "volume", "37"]);
        player.command(&["set", "mute", "yes"]);
        assert_eq!(player.property("mute"), "yes");
        assert_eq!(player.property("volume").parse::<f64>().unwrap(), 37.0);
        player.command(&["set", "mute", "no"]);
        if name != "live.flv" {
            player.command(&["seek", "4", "absolute"]);
            player.wait(|| (time() - 4.0).abs() <= 1.0);
        }
        assert_eq!(player.property("pause"), "yes");
        let position = time();
        player.command(&["set", "pause", "no"]);
        player.wait(|| time() > position + 0.1);
        eprintln!("{name} interrupt_at={interrupt_at:?} decoded and resumed at {position:.2}s");
        player.command(&["stop"]);
        assert_eq!(player.property("idle-active"), "yes");
    }
}
