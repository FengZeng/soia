//! Read scalar properties only at diagnostic boundaries. Regular sampling
//! never waits on mpv and never holds a timeline lock across a property read.
use super::ffi::{mpv_format, mpv_get_property, mpv_get_property_async, MpvEventProperty};
use crate::diagnostics::{PlaybackDiagnostics, Sample};
use std::ffi::c_void;

// Only used immediately before seek/unload and at keep-open EOF. The counter
// may reset or disappear before an asynchronous result can be obtained.
pub(super) unsafe fn frame_drops(client: *mut c_void) -> Option<u64> {
    let mut value = 0i64;
    let result = unsafe { mpv_get_property(client, c"frame-drop-count".as_ptr(),
        mpv_format::MPV_FORMAT_INT64, (&mut value as *mut i64).cast()) };
    if result < 0 { return None; }
    value.try_into().ok()
}

struct Pending {
    generation: u64,
    trigger: &'static str,
    sample: Sample,
    waiting: u8,
}

// One bounded batch per player. Finish with partial data if another boundary
// arrives first. The request ID prevents a late reply crossing that boundary.
#[derive(Default)]
pub(super) struct RenderProbe {
    batch: u64,
    pending: Option<Pending>,
}

impl RenderProbe {
    pub fn flush(&mut self, log: &PlaybackDiagnostics) {
        if let Some(p) = self.pending.take() {
            log.sample(p.generation, p.trigger, p.sample);
        }
    }

    pub unsafe fn request(&mut self, client: *mut c_void, log: &PlaybackDiagnostics,
        generation: u64, trigger: &'static str, sample: Sample,
    ) {
        self.flush(log);
        self.batch = self.batch.wrapping_add(8);
        let mut waiting = 0;
        let mut read = |slot: u64, name: &std::ffi::CStr, format| {
            if unsafe { mpv_get_property_async(client, self.batch | slot, name.as_ptr(), format) } >= 0 {
                waiting |= 1 << slot;
            }
        };
        read(0, c"frame-drop-count", mpv_format::MPV_FORMAT_INT64);
        if matches!(trigger, "ready" | "periodic" | "av_desync" | "speed_changed") {
            read(1, c"avsync", mpv_format::MPV_FORMAT_DOUBLE);
        }
        if matches!(trigger, "ready" | "periodic" | "av_desync") {
            read(2, c"container-fps", mpv_format::MPV_FORMAT_DOUBLE);
            read(3, c"display-fps", mpv_format::MPV_FORMAT_DOUBLE);
            if sample.speed.is_none() { read(4, c"speed", mpv_format::MPV_FORMAT_DOUBLE); }
            read(5, c"estimated-display-fps", mpv_format::MPV_FORMAT_DOUBLE);
            read(6, c"decoder-frame-drop-count", mpv_format::MPV_FORMAT_INT64);
        }
        self.pending = Some(Pending { generation, trigger, sample, waiting });
        if waiting == 0 { self.flush(log); }
    }

    pub unsafe fn reply(&mut self, log: &PlaybackDiagnostics, id: u64, property: Option<&MpvEventProperty>) {
        let Some(p) = &mut self.pending else { return };
        let slot = id & 7;
        let mask = 1 << slot;
        if id & !7 != self.batch || p.waiting & mask == 0 { return; }
        p.waiting &= !mask;
        if let Some(prop) = property.filter(|p| !p.data.is_null()) {
            match (slot, &prop.format) {
                (0, mpv_format::MPV_FORMAT_INT64) => {
                    p.sample.drops = unsafe { *prop.data.cast::<i64>() }.try_into().ok();
                }
                (6, mpv_format::MPV_FORMAT_INT64) => {
                    p.sample.decoder_drops = unsafe { *prop.data.cast::<i64>() }.try_into().ok();
                }
                (_, mpv_format::MPV_FORMAT_DOUBLE) => {
                    let value = unsafe { *prop.data.cast::<f64>() };
                    match slot {
                        1 => p.sample.avsync_s = Some(value),
                        2 => p.sample.source_fps = Some(value),
                        3 => p.sample.display_fps = Some(value),
                        4 => p.sample.speed = Some(value),
                        5 => p.sample.estimated_display_fps = Some(value),
                        _ => {}
                    }
                }
                _ => {}
            }
        }
        if p.waiting == 0 { self.flush(log); }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    fn samples(log: &PlaybackDiagnostics) -> Vec<Value> {
        log.report().lines().map(|row| serde_json::from_str::<Value>(row).unwrap())
            .filter(|row| row["event"] == "playback.sample").collect()
    }

    #[test]
    fn batches_accept_out_of_order_replies_once_and_flush_partial_data_at_boundaries() {
        let log = PlaybackDiagnostics::new(drop, "0.2.15", None, None);
        log.requested(1, "local", None, None);
        log.committed(1, Some(1), None, 1, 0.0, true, false, false);
        let pending = |trigger| Pending { generation: 1, trigger, sample: Sample::default(), waiting: 0b1111 };
        let mut probe = RenderProbe { batch: 8, pending: Some(pending("ready")) };
        let mut count = 7i64;
        let mut sync = -0.025f64;
        let counter = MpvEventProperty {
            name: c"frame-drop-count".as_ptr(), format: mpv_format::MPV_FORMAT_INT64,
            data: (&mut count as *mut i64).cast(),
        };
        let offset = MpvEventProperty {
            name: c"avsync".as_ptr(), format: mpv_format::MPV_FORMAT_DOUBLE,
            data: (&mut sync as *mut f64).cast(),
        };
        unsafe {
            probe.reply(&log, 9, Some(&offset));
            probe.reply(&log, 9, None);
            probe.reply(&log, 11, None);
            probe.reply(&log, 8, Some(&counter));
            assert!(samples(&log).is_empty());
            probe.reply(&log, 10, None);
            probe.batch = 16;
            probe.pending = Some(pending("periodic"));
            probe.reply(&log, 8, Some(&counter));
            probe.reply(&log, 17, Some(&counter));
            probe.flush(&log);
            probe.reply(&log, 16, Some(&counter));
        }
        let rows = samples(&log);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["frame_drop_count"], 7);
        assert_eq!(rows[0]["avsync_ms"], -25.0);
        assert!(rows[0]["display_fps"].is_null());
        assert!(rows[1]["frame_drop_count"].is_null());
        assert!(rows[1]["avsync_ms"].is_null());
        assert_eq!(rows[1]["dropped_frames"], 7);
    }
}
