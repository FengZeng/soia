use super::ffi;
use std::ffi::{c_char, c_int, c_void, CString};
use std::path::Path;
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio::sync::mpsc::Sender;

const AV_TIME_BASE_Q: ffi::AVRational = ffi::AVRational {
    num: 1,
    den: 1_000_000,
};
const CUSTOM_AVIO_BUFFER_SIZE: usize = 64 * 1024;

#[derive(Clone)]
pub(crate) struct StreamInput {
    pub(crate) source: crate::media_gateway::FfmpegAvioInput,
}

#[derive(Clone)]
pub(crate) struct RemuxInput {
    pub(crate) id: u64,
    pub(crate) video: StreamInput,
    pub(crate) audio: StreamInput,
}

#[derive(Clone, Copy)]
pub(crate) enum ProgressiveFormat {
    MpegTs,
    FragmentedMp4,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RemuxEnd {
    Eof { tail_us: Option<i64> },
    Cancelled,
}

#[derive(Debug, PartialEq, Eq)]
enum RemuxAbort {
    Cancelled,
    Failed(String),
}

impl From<String> for RemuxAbort {
    fn from(message: String) -> Self {
        Self::Failed(message)
    }
}

#[derive(Default, Debug)]
struct TrackProgress {
    packets: u64,
    last_time_us: Option<i64>,
    eof: bool,
}

impl TrackProgress {
    fn record(&mut self, timestamp: i64) {
        self.packets += 1;
        self.last_time_us = (timestamp != i64::MIN).then_some(timestamp);
    }
}

#[derive(Default)]
struct RemuxProgress {
    stage: &'static str,
    video: TrackProgress,
    audio: TrackProgress,
}

impl RemuxProgress {
    // A clean trailer alone can also describe an empty or truncated track.
    // Only use comparable clocks from two completed tracks for end detection.
    fn tail_us(&self) -> Option<i64> {
        let video = self.video.last_time_us?;
        let audio = self.audio.last_time_us?;
        (self.video.eof && self.audio.eof && video > 0 && audio > 0
            && video.abs_diff(audio) <= 2_000_000).then_some(video.max(audio))
    }
}

/// Runs on a blocking worker and sends muxed byte chunks to the TCP task.
pub(crate) fn remux_progressive(
    input: RemuxInput,
    format: ProgressiveFormat,
    cancelled: Arc<AtomicBool>,
    packets: Sender<Vec<u8>>,
) -> Result<RemuxEnd, String> {
    ensure_network_ready()?;
    let output = match format {
        ProgressiveFormat::MpegTs => {
            OutputTarget::custom("mpegts", vec![("flush_packets", "1")], packets)
        }
        ProgressiveFormat::FragmentedMp4 => OutputTarget::custom(
            "mp4",
            vec![
                ("movflags", "frag_keyframe+empty_moov+default_base_moof"),
                ("frag_duration", "2000000"),
                ("flush_packets", "1"),
            ],
            packets,
        ),
    };
    remux(input, output, cancelled)
}

/// Produces a file-backed CMAF/HLS playlist and segments in `output_dir`.
pub(crate) fn remux_hls(
    input: RemuxInput,
    output_dir: &Path,
    segment_duration_seconds: u32,
    cancelled: Arc<AtomicBool>,
) -> Result<RemuxEnd, String> {
    ensure_network_ready()?;
    let playlist = output_dir.join("playlist.m3u8");
    let segment_pattern = output_dir.join("segment-%05d.m4s");
    let output = OutputTarget::file(
        "hls",
        &playlist,
        vec![
            ("hls_time", segment_duration_seconds.to_string()),
            ("hls_list_size", "0".to_string()),
            ("hls_segment_type", "fmp4".to_string()),
            ("hls_fmp4_init_filename", "init.mp4".to_string()),
            (
                "hls_segment_filename",
                segment_pattern.to_string_lossy().into_owned(),
            ),
            ("hls_flags", "independent_segments+temp_file".to_string()),
        ],
    )?;
    remux(input, output, cancelled)
}

fn ensure_network_ready() -> Result<(), String> {
    static NETWORK_INIT: std::sync::OnceLock<Result<(), c_int>> = std::sync::OnceLock::new();
    NETWORK_INIT
        .get_or_init(|| {
            let result = unsafe { ffi::avformat_network_init() };
            (result >= 0).then_some(()).ok_or(result)
        })
        .as_ref()
        .map_err(|error| format!("FFmpeg network initialization failed: {}", error_message(*error)))
        .copied()
}

fn remux(input: RemuxInput, target: OutputTarget, cancelled: Arc<AtomicBool>) -> Result<RemuxEnd, String> {
    let id = input.id;
    let mut progress = RemuxProgress::default();
    // Context cleanup can block in a trailer write. Preserve the outcome from
    // the operation that stopped the worker, even if the GET has since closed.
    let end = match run_remux(input, target, cancelled, &mut progress) {
        Ok(()) => Ok(RemuxEnd::Eof { tail_us: progress.tail_us() }),
        Err(RemuxAbort::Cancelled) => Ok(RemuxEnd::Cancelled),
        Err(RemuxAbort::Failed(message)) => Err(message),
    };
    let outcome = match &end {
        Ok(RemuxEnd::Eof { .. }) => "eof",
        Ok(RemuxEnd::Cancelled) => "cancelled",
        Err(_) => "failed",
    };
    log::info!(
        target: "soia::gateway",
        "casting: remux_id={id} producer={outcome} stage={} video={:?} audio={:?} failure={:?}",
        progress.stage, progress.video, progress.audio, end.as_ref().err(),
    );
    end.map_err(|error| format!("remux_id={id} stage={} {error}", progress.stage))
}

fn run_remux(
    input: RemuxInput,
    target: OutputTarget,
    cancelled: Arc<AtomicBool>,
    progress: &mut RemuxProgress,
) -> Result<(), RemuxAbort> {
    progress.stage = "open_video";
    let mut video = InputContext::open(input.video, ffi::AVMEDIA_TYPE_VIDEO, input.id, cancelled.clone())?;
    progress.stage = "open_audio";
    let mut audio = InputContext::open(input.audio, ffi::AVMEDIA_TYPE_AUDIO, input.id, cancelled.clone())?;
    if cancelled.load(Ordering::Acquire) {
        return Err(RemuxAbort::Cancelled);
    }
    progress.stage = "open_output";
    let mut output = OutputContext::new(target, cancelled.clone())?;
    let video_map = output.copy_stream(&video)?;
    let audio_map = output.copy_stream(&audio)?;
    output.write_header()?;

    let mut video_packet = Packet::new()?;
    let mut audio_packet = Packet::new()?;
    progress.stage = "read_video";
    progress.video.eof = !video.read_next_selected(&mut video_packet)?;
    progress.stage = "read_audio";
    progress.audio.eof = !audio.read_next_selected(&mut audio_packet)?;

    while !progress.video.eof || !progress.audio.eof {
        if cancelled.load(Ordering::Acquire) {
            return Err(RemuxAbort::Cancelled);
        }

        let write_video = progress.audio.eof || (!progress.video.eof
            && packet_time(video_packet.as_ref(), video_map.time_base)
                <= packet_time(audio_packet.as_ref(), audio_map.time_base));

        if write_video {
            progress.stage = "write_video";
            let timestamp = packet_time(video_packet.as_ref(), video_map.time_base);
            output.write_packet(video_packet.as_mut(), video_map)?;
            progress.video.record(timestamp);
            progress.stage = "read_video";
            progress.video.eof = !video.read_next_selected(&mut video_packet)?;
        } else {
            progress.stage = "write_audio";
            let timestamp = packet_time(audio_packet.as_ref(), audio_map.time_base);
            output.write_packet(audio_packet.as_mut(), audio_map)?;
            progress.audio.record(timestamp);
            progress.stage = "read_audio";
            progress.audio.eof = !audio.read_next_selected(&mut audio_packet)?;
        }
    }

    progress.stage = "trailer";
    if cancelled.load(Ordering::Acquire) {
        return Err(RemuxAbort::Cancelled);
    }
    output.finish()
}

fn packet_time(packet: &ffi::AVPacket, time_base: ffi::AVRational) -> i64 {
    let timestamp = if packet.dts == i64::MIN {
        packet.pts
    } else {
        packet.dts
    };
    if timestamp == i64::MIN {
        i64::MIN
    } else {
        unsafe { ffi::av_rescale_q(timestamp, time_base, AV_TIME_BASE_Q) }
    }
}

struct InputContext {
    raw: *mut ffi::AVFormatContext,
    selected_stream_index: c_int,
    selected_stream: *mut ffi::AVStream,
    custom_io: CustomInputIo,
}

struct CustomInputIo {
    raw: *mut ffi::AVIOContext,
    bridge: *mut InputBridge,
}

struct InputBridge {
    source: crate::media_gateway::RemuxReader,
    cancelled: Arc<AtomicBool>,
    interrupted: AtomicBool,
}

impl CustomInputIo {
    fn bridge(&self) -> &InputBridge {
        // Only inspect the source between FFmpeg calls, while this object
        // still owns the opaque allocation.
        unsafe { &*self.bridge }
    }

    fn check_open(&self, result: c_int, operation: &str) -> Result<(), RemuxAbort> {
        let bridge = self.bridge();
        check_io(result, operation, bridge.source.read_failure(), bridge.interrupted.load(Ordering::Acquire))
    }
}

// FFmpeg can translate an interrupted callback into invalid data, EOF or a
// partial packet. Only an observed interruption explains such a result.
fn check_io(result: c_int, operation: &str, read_failure: Option<&str>, interrupted: bool) -> Result<(), RemuxAbort> {
    if let Some(failure) = read_failure {
        return Err(RemuxAbort::Failed(failure.to_owned()));
    }
    if interrupted {
        return Err(RemuxAbort::Cancelled);
    }
    if result < 0 {
        return Err(RemuxAbort::Failed(format!("FFmpeg could not {operation}: {}", error_message(result))));
    }
    Ok(())
}

fn packet_available(result: c_int, read_failure: Option<&str>, interrupted: bool) -> Result<bool, RemuxAbort> {
    let eof = result == ffi::AVERROR_EOF;
    check_io(if eof { 0 } else { result }, "read an input packet", read_failure, interrupted)?;
    Ok(!eof)
}

impl InputContext {
    fn open(
        input: StreamInput,
        media_type: c_int,
        remux_id: u64,
        cancelled: Arc<AtomicBool>,
    ) -> Result<Self, RemuxAbort> {
        if cancelled.load(Ordering::Acquire) {
            return Err(RemuxAbort::Cancelled);
        }
        let label = if media_type == ffi::AVMEDIA_TYPE_VIDEO { "video" } else { "audio" };
        let source = input.source.open(cancelled.clone(), remux_id, label)
            .map_err(|_| "FFmpeg could not create a gateway input client".to_string())?;
        let source = crate::media_gateway::RemuxReader::new(source, media_type == ffi::AVMEDIA_TYPE_AUDIO);
        let mut raw = unsafe { ffi::avformat_alloc_context() };
        if raw.is_null() {
            return Err(RemuxAbort::Failed("FFmpeg could not allocate an input context".to_string()));
        }

        let custom_io = match attach_custom_input_io(raw, source, cancelled) {
            Ok(custom_io) => custom_io,
            Err(error) => {
                unsafe { ffi::avformat_free_context(raw) };
                return Err(error.into());
            }
        };

        let mut options = ptr::null_mut();
        let result = unsafe {
            ffi::avformat_open_input(&mut raw, ptr::null(), ptr::null(), &mut options)
        };
        unsafe { ffi::av_dict_free(&mut options) };
        if let Err(error) = custom_io.check_open(result, "open the custom media gateway input") {
            unsafe { ffi::avformat_close_input(&mut raw) };
            return Err(error);
        }

        let result = unsafe { ffi::avformat_find_stream_info(raw, ptr::null_mut()) };
        if let Err(error) = custom_io.check_open(result, "read media gateway stream information") {
            unsafe { ffi::avformat_close_input(&mut raw) };
            return Err(error);
        }

        let Some((selected_stream_index, selected_stream)) =
            (unsafe { first_stream_of_type(raw, media_type) })
        else {
            unsafe { ffi::avformat_close_input(&mut raw) };
            return Err(RemuxAbort::Failed(format!("FFmpeg found no {label} stream in the media gateway input")));
        };

        Ok(Self {
            raw,
            selected_stream_index,
            selected_stream,
            custom_io,
        })
    }

    fn read_next_selected(&mut self, packet: &mut Packet) -> Result<bool, RemuxAbort> {
        loop {
            if self.custom_io.bridge().cancelled.load(Ordering::Acquire) {
                return Err(RemuxAbort::Cancelled);
            }
            unsafe { ffi::av_packet_unref(packet.raw) };
            let result = unsafe { ffi::av_read_frame(self.raw, packet.raw) };
            let bridge = self.custom_io.bridge();
            if !packet_available(result, bridge.source.read_failure(), bridge.interrupted.load(Ordering::Acquire))? {
                return Ok(false);
            }
            if unsafe { (*packet.raw).stream_index } == self.selected_stream_index {
                return Ok(true);
            }
        }
    }
}

impl Drop for InputContext {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            unsafe { ffi::avformat_close_input(&mut self.raw) };
        }
    }
}

fn attach_custom_input_io(
    format_context: *mut ffi::AVFormatContext,
    source: crate::media_gateway::RemuxReader,
    cancelled: Arc<AtomicBool>,
) -> Result<CustomInputIo, String> {
    let buffer = unsafe { ffi::av_malloc(CUSTOM_AVIO_BUFFER_SIZE) }.cast::<u8>();
    if buffer.is_null() {
        return Err("FFmpeg could not allocate an input buffer".to_string());
    }
    let bridge = Box::into_raw(Box::new(InputBridge { source, cancelled, interrupted: AtomicBool::new(false) }));
    let io = unsafe {
        ffi::avio_alloc_context(
            buffer,
            CUSTOM_AVIO_BUFFER_SIZE as c_int,
            0,
            bridge.cast(),
            Some(read_packet),
            None,
            Some(seek_input),
        )
    };
    if io.is_null() {
        unsafe {
            drop(Box::from_raw(bridge));
            ffi::av_free(buffer.cast());
        }
        return Err("FFmpeg could not create a custom input stream".to_string());
    }
    unsafe {
        (*format_context).interrupt_callback = ffi::AVIOInterruptCB {
            callback: Some(interrupt_callback),
            opaque: bridge.cast(),
        };
        (*format_context).pb = io;
        (*format_context).flags |= ffi::AVFMT_FLAG_CUSTOM_IO;
    }
    Ok(CustomInputIo { raw: io, bridge })
}

impl Drop for CustomInputIo {
    fn drop(&mut self) {
        unsafe {
            ffi::avio_context_free(&mut self.raw);
            drop(Box::from_raw(self.bridge));
        }
    }
}

unsafe fn first_stream_of_type(
    context: *mut ffi::AVFormatContext,
    media_type: c_int,
) -> Option<(c_int, *mut ffi::AVStream)> {
    for index in 0..(*context).nb_streams as usize {
        let stream = *(*context).streams.add(index);
        if !stream.is_null()
            && !(*stream).codecpar.is_null()
            && (*(*stream).codecpar).codec_type == media_type
        {
            return Some((index as c_int, stream));
        }
    }
    None
}

#[derive(Clone, Copy)]
struct StreamMap {
    output_stream: *mut ffi::AVStream,
    output_index: c_int,
    time_base: ffi::AVRational,
}

enum OutputTarget {
    Custom {
        format: CString,
        options: Vec<(String, String)>,
        packets: Sender<Vec<u8>>,
    },
    File {
        format: CString,
        path: CString,
        options: Vec<(String, String)>,
    },
}

impl OutputTarget {
    fn custom(
        format: &str,
        options: Vec<(&str, &str)>,
        packets: Sender<Vec<u8>>,
    ) -> Self {
        Self::Custom {
            format: CString::new(format).expect("static FFmpeg format has no NUL"),
            options: options
                .into_iter()
                .map(|(key, value)| (key.to_string(), value.to_string()))
                .collect(),
            packets,
        }
    }

    fn file(format: &str, path: &Path, options: Vec<(&str, String)>) -> Result<Self, String> {
        Ok(Self::File {
            format: c_string(format, "output format")?,
            path: c_string(&path.to_string_lossy(), "output path")?,
            options: options
                .into_iter()
                .map(|(key, value)| (key.to_string(), value))
                .collect(),
        })
    }
}

struct OutputContext {
    raw: *mut ffi::AVFormatContext,
    custom_io: Option<CustomIo>,
    file_io_open: bool,
    header_written: bool,
    options: Vec<(String, String)>,
    cancelled: Arc<AtomicBool>,
}

struct CustomIo {
    raw: *mut ffi::AVIOContext,
    sink: *mut PacketSink,
}

struct PacketSink {
    cancelled: Arc<AtomicBool>,
    interrupted: AtomicBool,
    packets: Sender<Vec<u8>>,
}

impl OutputContext {
    fn new(target: OutputTarget, cancelled: Arc<AtomicBool>) -> Result<Self, String> {
        let (format, filename, options, custom_packets) = match target {
            OutputTarget::Custom {
                format,
                options,
                packets,
            } => (format, None, options, Some(packets)),
            OutputTarget::File {
                format,
                path,
                options,
            } => (format, Some(path), options, None),
        };
        let mut raw = ptr::null_mut();
        let result = unsafe {
            ffi::avformat_alloc_output_context2(
                &mut raw,
                ptr::null(),
                format.as_ptr(),
                filename.as_ref().map_or(ptr::null(), |path| path.as_ptr()),
            )
        };
        if result < 0 || raw.is_null() {
            return Err(format!("FFmpeg could not create {} muxer: {}", format.to_string_lossy(), error_message(result)));
        }

        let mut output = Self {
            raw,
            custom_io: None,
            file_io_open: false,
            header_written: false,
            options,
            cancelled,
        };
        if let Some(packets) = custom_packets {
            output.attach_custom_io(packets)?;
        } else if let Some(path) = filename {
            let result = unsafe { ffi::avio_open(&mut (*raw).pb, path.as_ptr(), ffi::AVIO_FLAG_WRITE) };
            if result < 0 {
                return Err(format!("FFmpeg could not open output: {}", error_message(result)));
            }
            output.file_io_open = true;
        }
        Ok(output)
    }

    fn attach_custom_io(&mut self, packets: Sender<Vec<u8>>) -> Result<(), String> {
        let buffer = unsafe { ffi::av_malloc(CUSTOM_AVIO_BUFFER_SIZE) }.cast::<u8>();
        if buffer.is_null() {
            return Err("FFmpeg could not allocate an output buffer".to_string());
        }
        let sink = Box::into_raw(Box::new(PacketSink {
            cancelled: self.cancelled.clone(),
            interrupted: AtomicBool::new(false),
            packets,
        }));
        let io = unsafe {
            ffi::avio_alloc_context(
                buffer,
                CUSTOM_AVIO_BUFFER_SIZE as c_int,
                1,
                sink.cast(),
                None,
                Some(write_packet),
                None,
            )
        };
        if io.is_null() {
            unsafe {
                drop(Box::from_raw(sink));
                ffi::av_free(buffer.cast());
            }
            return Err("FFmpeg could not create a custom output stream".to_string());
        }
        unsafe {
            (*self.raw).pb = io;
            (*self.raw).flags |= ffi::AVFMT_FLAG_CUSTOM_IO;
        }
        self.custom_io = Some(CustomIo { raw: io, sink });
        Ok(())
    }

    fn copy_stream(&mut self, input: &InputContext) -> Result<StreamMap, String> {
        let output_stream = unsafe { ffi::avformat_new_stream(self.raw, ptr::null()) };
        if output_stream.is_null() {
            return Err("FFmpeg could not create an output stream".to_string());
        }
        let result = unsafe {
            ffi::avcodec_parameters_copy(
                (*output_stream).codecpar,
                (*input.selected_stream).codecpar,
            )
        };
        if result < 0 {
            return Err(format!("FFmpeg could not copy stream parameters: {}", error_message(result)));
        }
        unsafe { (*output_stream).time_base = (*input.selected_stream).time_base };
        Ok(StreamMap {
            output_stream,
            output_index: unsafe { (*output_stream).index },
            time_base: unsafe { (*input.selected_stream).time_base },
        })
    }

    fn check_write(&self, result: c_int, operation: &str) -> Result<(), RemuxAbort> {
        let interrupted = self.custom_io.as_ref().is_some_and(|io| unsafe {
            (*io.sink).interrupted.load(Ordering::Acquire)
        });
        check_io(result, operation, None, interrupted)
    }

    fn write_header(&mut self) -> Result<(), RemuxAbort> {
        let mut options = dictionary(&self.options)?;
        let result = unsafe { ffi::avformat_write_header(self.raw, &mut options) };
        unsafe { ffi::av_dict_free(&mut options) };
        self.header_written = result >= 0;
        self.check_write(result, "write the output header")
    }

    fn write_packet(&mut self, packet: *mut ffi::AVPacket, mapping: StreamMap) -> Result<(), RemuxAbort> {
        unsafe {
            (*packet).stream_index = mapping.output_index;
            ffi::av_packet_rescale_ts(packet, mapping.time_base, (*mapping.output_stream).time_base);
        }
        let result = unsafe { ffi::av_interleaved_write_frame(self.raw, packet) };
        if result < 0 {
            unsafe { ffi::av_packet_unref(packet) };
        }
        self.check_write(result, "write an output packet")
    }

    fn finish(&mut self) -> Result<(), RemuxAbort> {
        if !self.header_written {
            return Ok(());
        }
        let result = unsafe { ffi::av_write_trailer(self.raw) };
        self.header_written = false;
        self.check_write(result, "finalize the output")
    }
}

impl Drop for OutputContext {
    fn drop(&mut self) {
        if self.header_written {
            unsafe { ffi::av_write_trailer(self.raw) };
        }
        if let Some(custom_io) = self.custom_io.take() {
            let mut io = custom_io.raw;
            unsafe {
                ffi::avio_context_free(&mut io);
                drop(Box::from_raw(custom_io.sink));
            }
        } else if self.file_io_open {
            unsafe { ffi::avio_closep(&mut (*self.raw).pb) };
        }
        if !self.raw.is_null() {
            unsafe { ffi::avformat_free_context(self.raw) };
        }
    }
}

struct Packet {
    raw: *mut ffi::AVPacket,
}

impl Packet {
    fn new() -> Result<Self, String> {
        let raw = unsafe { ffi::av_packet_alloc() };
        (!raw.is_null())
            .then_some(Self { raw })
            .ok_or_else(|| "FFmpeg could not allocate a packet".to_string())
    }

    fn as_ref(&self) -> &ffi::AVPacket {
        unsafe { &*self.raw }
    }

    fn as_mut(&mut self) -> *mut ffi::AVPacket {
        self.raw
    }
}

impl Drop for Packet {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            unsafe { ffi::av_packet_free(&mut self.raw) };
        }
    }
}

unsafe extern "C" fn interrupt_callback(opaque: *mut c_void) -> c_int {
    let bridge = opaque.cast::<InputBridge>();
    if (&(*bridge).cancelled).load(Ordering::Acquire) {
        (*bridge).interrupted.store(true, Ordering::Release);
        return 1;
    }
    0
}

unsafe extern "C" fn read_packet(opaque: *mut c_void, data: *mut u8, size: c_int) -> c_int {
    if opaque.is_null() || data.is_null() || size <= 0 {
        return ffi::AVERROR_EXIT;
    }
    let bridge = opaque.cast::<InputBridge>();
    let source = &mut (*bridge).source;
    let buffer = std::slice::from_raw_parts_mut(data, size as usize);
    match source.read(buffer) {
        Ok(0) => ffi::AVERROR_EOF,
        Ok(read) => read.min(c_int::MAX as usize) as c_int,
        Err(_) if source.read_failure().is_some() => -libc::EIO,
        Err(_) => {
            (*bridge).interrupted.store(true, Ordering::Release);
            ffi::AVERROR_EXIT
        }
    }
}

unsafe extern "C" fn seek_input(opaque: *mut c_void, offset: i64, whence: c_int) -> i64 {
    if opaque.is_null() {
        return -1;
    }
    let bridge = opaque.cast::<InputBridge>();
    let result = (*bridge).source.seek(offset, whence);
    if result.is_err() && (&(*bridge).cancelled).load(Ordering::Acquire) {
        (*bridge).interrupted.store(true, Ordering::Release);
    }
    result.unwrap_or(-1)
}

unsafe extern "C" fn write_packet(
    opaque: *mut c_void,
    data: *const u8,
    size: c_int,
) -> c_int {
    if opaque.is_null() || data.is_null() || size < 0 {
        return ffi::AVERROR_EXIT;
    }
    let sink = &*opaque.cast::<PacketSink>();
    if sink.cancelled.load(Ordering::Acquire) {
        sink.interrupted.store(true, Ordering::Release);
        return ffi::AVERROR_EXIT;
    }
    let bytes = std::slice::from_raw_parts(data, size as usize).to_vec();
    if sink.packets.blocking_send(bytes).is_err() {
        // The TCP future can be dropped before its cancellation guard runs.
        sink.interrupted.store(true, Ordering::Release);
        return ffi::AVERROR_EXIT;
    }
    size
}

fn dictionary(values: &[(String, String)]) -> Result<*mut ffi::AVDictionary, String> {
    let mut options = ptr::null_mut();
    for (key, value) in values {
        set_dictionary_value(&mut options, key, value)?;
    }
    Ok(options)
}

fn set_dictionary_value(
    dictionary: &mut *mut ffi::AVDictionary,
    key: &str,
    value: &str,
) -> Result<(), String> {
    let key = c_string(key, "FFmpeg option name")?;
    let value = c_string(value, "FFmpeg option value")?;
    let result = unsafe { ffi::av_dict_set(dictionary, key.as_ptr(), value.as_ptr(), 0) };
    if result < 0 {
        return Err(format!("FFmpeg could not set option {}: {}", key.to_string_lossy(), error_message(result)));
    }
    Ok(())
}

fn c_string(value: &str, label: &str) -> Result<CString, String> {
    CString::new(value).map_err(|_| format!("{label} contains a NUL byte"))
}

fn error_message(error: c_int) -> String {
    let mut buffer = [0 as c_char; 256];
    let result = unsafe { ffi::av_strerror(error, buffer.as_mut_ptr(), buffer.len()) };
    if result < 0 {
        return format!("FFmpeg error {error}");
    }
    unsafe { std::ffi::CStr::from_ptr(buffer.as_ptr()) }
        .to_string_lossy()
        .into_owned()
}

#[cfg(test)]
mod tests {
    use super::{check_io, ensure_network_ready, ffi, packet_available, write_packet, PacketSink, RemuxAbort};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    #[test]
    fn remux_tail_requires_both_tracks_to_reach_a_matching_end() {
        let mut progress = super::RemuxProgress::default();
        progress.video.record(685_837_000);
        progress.video.eof = true;
        assert_eq!(progress.tail_us(), None);
        progress.audio.record(685_973_333);
        assert_eq!(progress.tail_us(), None);
        progress.audio.eof = true;
        assert_eq!(progress.tail_us(), Some(685_973_333));
        progress.audio.record(610_000_000);
        assert_eq!(progress.tail_us(), None);
        progress.audio.record(i64::MIN);
        assert_eq!(progress.tail_us(), None);
    }

    #[test]
    fn only_a_clean_demuxer_eof_ends_a_track() {
        assert_eq!(packet_available(0, None, false), Ok(true));
        assert_eq!(packet_available(ffi::AVERROR_EOF, None, false), Ok(false));
        for result in [ffi::AVERROR_EXIT, -libc::EIO] {
            assert!(matches!(packet_available(result, None, false), Err(RemuxAbort::Failed(_))));
        }
    }

    #[test]
    fn avio_failure_takes_precedence_over_eof_and_partial_packets() {
        let failure = "AVIO read failed kind=UnexpectedEof offset=42";
        for result in [ffi::AVERROR_EOF, ffi::AVERROR_EXIT, -libc::EIO, 0] {
            for interrupted in [false, true] {
                assert_eq!(packet_available(result, Some(failure), interrupted), Err(RemuxAbort::Failed(failure.into())));
                assert_eq!(check_io(result, "open", Some(failure), interrupted), Err(RemuxAbort::Failed(failure.into())));
            }
            assert_eq!(packet_available(result, None, true), Err(RemuxAbort::Cancelled));
        }
    }

    #[test]
    fn output_only_reports_cancellation_when_the_callback_aborted() {
        for cancelled in [false, true] {
            let (packets, receiver) = tokio::sync::mpsc::channel(1);
            let mut sink = PacketSink {
                cancelled: Arc::new(AtomicBool::new(cancelled)),
                interrupted: AtomicBool::new(false),
                packets,
            };
            // A late cancellation flag alone cannot turn an FFmpeg error into an interruption.
            let observed = || sink.interrupted.load(Ordering::Acquire);
            assert!(matches!(check_io(-libc::EIO, "write", None, observed()), Err(RemuxAbort::Failed(_))));
            drop(receiver);
            let result = unsafe { write_packet(std::ptr::from_mut(&mut sink).cast(), [1u8].as_ptr(), 1) };
            assert_eq!(result, ffi::AVERROR_EXIT);
            assert_eq!(check_io(result, "write", None, sink.interrupted.load(Ordering::Acquire)), Err(RemuxAbort::Cancelled));
        }
    }

    #[test]
    fn initializes_the_bundled_ffmpeg_network_api() {
        ensure_network_ready().expect("bundled FFmpeg network API should initialize");
    }
}
