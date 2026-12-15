//! Software video output used when gtk4paintablesink is not installed.
//!
//! The appsink queues decoded RGBA frames; the GTK main thread pulls them
//! without blocking and uploads each one as a GdkMemoryTexture. Audio stays in
//! the playbin pipeline; only the video sink is replaced.
use gst::prelude::*;
use gstreamer_app::AppSink;
use gtk::{gdk, glib};
use std::sync::{Arc, Mutex};

const PARTS: [&str; 4] = ["videoconvert", "videoscale", "capsfilter", "appsink"];

#[derive(Debug)]
pub(super) struct SinkError {
    pub missing: Vec<&'static str>,
}

struct Frame {
    width: i32,
    height: i32,
    stride: usize,
    data: Vec<u8>,
}

pub(super) struct SoftwareVideo {
    bin: gst::Bin,
    sink: AppSink,
    latest: Arc<Mutex<Option<Frame>>>,
}

impl SoftwareVideo {
    pub(super) fn build() -> Result<Self, SinkError> {
        let mut made: [Option<gst::Element>; 4] = Default::default();
        let mut missing = Vec::new();
        for (slot, name) in made.iter_mut().zip(PARTS) {
            match gst::ElementFactory::make(name).build() {
                Ok(element) => *slot = Some(element),
                Err(_) => missing.push(name),
            }
        }
        if !missing.is_empty() {
            return Err(SinkError { missing });
        }
        let [Some(convert), Some(scale), Some(filter), Some(sink)] = made else {
            return Err(SinkError {
                missing: Vec::new(),
            });
        };
        let sink = sink.downcast::<AppSink>().map_err(|_| SinkError {
            missing: Vec::new(),
        })?;
        sink.set_sync(true);
        sink.set_max_buffers(2);
        sink.set_drop(true);
        sink.set_enable_last_sample(false);
        let caps = gst::Caps::builder("video/x-raw")
            .field("format", "RGBA")
            .build();
        filter.set_property("caps", &caps);
        let bin = gst::Bin::new();
        for element in [&convert, &scale, &filter, sink.upcast_ref()] {
            bin.add(element).map_err(|_| SinkError {
                missing: Vec::new(),
            })?;
        }
        gst::Element::link_many([&convert, &scale, &filter, sink.upcast_ref()]).map_err(|_| {
            SinkError {
                missing: Vec::new(),
            }
        })?;
        let pad = convert.static_pad("sink").ok_or(SinkError {
            missing: Vec::new(),
        })?;
        let ghost = gst::GhostPad::with_target(&pad).map_err(|_| SinkError {
            missing: Vec::new(),
        })?;
        bin.add_pad(&ghost).map_err(|_| SinkError {
            missing: Vec::new(),
        })?;
        Ok(Self {
            bin,
            sink,
            latest: Arc::new(Mutex::new(None)),
        })
    }

    pub(super) fn element(&self) -> &gst::Element {
        self.bin.upcast_ref()
    }

    /// Called from the GTK main thread while the player window is open.
    pub(super) fn render(&self, picture: &gtk::Picture) {
        while let Some(sample) = self.sink.try_pull_sample(gst::ClockTime::ZERO) {
            if let Some(frame) = frame(&sample) {
                if let Ok(mut latest) = self.latest.lock() {
                    *latest = Some(frame);
                }
            }
        }
        let frame = self.latest.lock().ok().and_then(|mut latest| latest.take());
        let Some(frame) = frame else {
            return;
        };
        let bytes = glib::Bytes::from_owned(frame.data);
        let texture = gdk::MemoryTexture::new(
            frame.width,
            frame.height,
            gdk::MemoryFormat::R8g8b8a8,
            &bytes,
            frame.stride,
        );
        picture.set_paintable(Some(&texture));
    }

    pub(super) fn clear(&self) {
        if let Ok(mut latest) = self.latest.lock() {
            *latest = None;
        }
    }
}

fn frame(sample: &gst::Sample) -> Option<Frame> {
    let info = gstreamer_video::VideoInfo::from_caps(sample.caps()?).ok()?;
    if info.format() != gstreamer_video::VideoFormat::Rgba {
        return None;
    }
    let stride = usize::try_from(*info.stride().first()?).ok()?;
    let height = usize::try_from(info.height()).ok()?;
    let width = usize::try_from(info.width()).ok()?;
    if width == 0 || height == 0 || stride < width * 4 {
        return None;
    }
    let size = stride.checked_mul(height)?;
    let buffer = sample.buffer()?;
    let readable = buffer.map_readable().ok()?;
    let data = readable.as_slice();
    if data.len() < size {
        return None;
    }
    Some(Frame {
        width: i32::try_from(width).ok()?,
        height: i32::try_from(height).ok()?,
        stride,
        data: data[..size].to_vec(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use gtk::prelude::*;
    use std::hash::{Hash, Hasher};
    use std::time::{Duration, Instant};

    #[test]
    fn software_sink_builds() {
        if gst::init().is_err() {
            return;
        }
        if PARTS
            .iter()
            .any(|name| gst::ElementFactory::find(name).is_none())
        {
            return;
        }
        let video = SoftwareVideo::build().expect("software video sink");
        assert_eq!(video.sink.max_buffers(), 2);
        assert!(video.element().is::<gst::Bin>());
    }

    #[test]
    #[ignore = "requires a display and H.264/AAC encoders"]
    fn software_output_plays_pauses_seeks_and_finishes() {
        gst::init().expect("gstreamer");
        gtk::init().expect("gtk");
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("sample.mp4");
        let launch = format!(
            "videotestsrc num-buffers=900 pattern=ball ! video/x-raw,width=320,height=240,framerate=30/1 ! x264enc tune=zerolatency ! h264parse ! mp4mux name=mux ! filesink location={} audiotestsrc num-buffers=900 wave=sine ! audio/x-raw,rate=48000,channels=2 ! avenc_aac ! mux.",
            path.display()
        );
        let maker = gst::parse::launch(&launch)
            .expect("parse media")
            .downcast::<gst::Pipeline>()
            .expect("pipeline");
        maker.set_state(gst::State::Playing).expect("make media");
        assert!(
            wait(
                maker.upcast_ref::<gst::Element>(),
                Duration::from_secs(10),
                |message| matches!(message.view(), gst::MessageView::Eos(_)),
            ),
            "test media should be written"
        );
        maker.set_state(gst::State::Null).expect("stop maker");
        let second = dir.path().join("second.mp4");
        std::fs::copy(&path, &second).expect("second source");

        let picture = gtk::Picture::new();
        let video = SoftwareVideo::build().expect("software video sink");
        let pipeline = gst::ElementFactory::make("playbin3")
            .build()
            .expect("playbin3");
        pipeline.set_property("video-sink", video.element());
        pipeline.set_property("uri", format!("file://{}", path.display()));
        pipeline.set_state(gst::State::Playing).expect("play");

        let deadline = Instant::now() + Duration::from_millis(1500);
        let mut frames = std::collections::HashSet::new();
        let mut next_sample = Instant::now();
        while Instant::now() < deadline {
            video.render(&picture);
            if Instant::now() >= next_sample {
                next_sample = Instant::now() + Duration::from_millis(100);
                if let Some(paintable) = picture.paintable() {
                    if let Some(texture) = paintable.downcast_ref::<gdk::Texture>() {
                        frames.insert(digest(&texture.save_to_png_bytes()));
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            frames.len() >= 3,
            "expected moving video frames, got {}",
            frames.len()
        );
        let playing = position(&pipeline);
        assert!(playing > 0, "position should advance");

        pipeline.set_state(gst::State::Paused).expect("pause");
        std::thread::sleep(Duration::from_millis(200));
        let paused = position(&pipeline);
        std::thread::sleep(Duration::from_millis(500));
        assert!(
            position(&pipeline) <= paused + 50,
            "position must not advance while paused"
        );

        pipeline
            .seek_simple(
                gst::SeekFlags::FLUSH | gst::SeekFlags::ACCURATE,
                gst::ClockTime::from_seconds(19),
            )
            .expect("seek while paused");
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && position(&pipeline) < 18500 {
            video.render(&picture);
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            position(&pipeline) >= 18500,
            "paused seek should move to 19s, got {}",
            position(&pipeline)
        );

        pipeline.set_state(gst::State::Playing).expect("resume");
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && position(&pipeline) < 19500 {
            video.render(&picture);
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            position(&pipeline) >= 19500,
            "playback should continue after a paused seek, got {}",
            position(&pipeline)
        );

        let bus = pipeline.bus().expect("playbin bus");
        let deadline = Instant::now() + Duration::from_secs(15);
        let mut eos = false;
        while Instant::now() < deadline {
            video.render(&picture);
            if let Some(message) = bus.timed_pop(gst::ClockTime::from_mseconds(20)) {
                match message.view() {
                    gst::MessageView::Eos(_) => {
                        eos = true;
                        break;
                    }
                    gst::MessageView::Error(error) => panic!("playback error: {error:?}"),
                    _ => {}
                }
            }
        }
        assert!(eos, "playback should reach EOS");
        pipeline
            .set_state(gst::State::Paused)
            .expect("pause at eos");
        pipeline
            .seek_simple(
                gst::SeekFlags::FLUSH | gst::SeekFlags::ACCURATE,
                gst::ClockTime::ZERO,
            )
            .expect("rewind");
        video.clear();
        pipeline.set_state(gst::State::Null).expect("teardown");

        pipeline.set_property("volume", 0.5);
        assert!((pipeline.property::<f64>("volume") - 0.5).abs() < f64::EPSILON);
        pipeline.set_property("uri", format!("file://{}", second.display()));
        pipeline.set_state(gst::State::Playing).expect("reopen");
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && position(&pipeline) < 500 {
            video.render(&picture);
            if let Some(message) = bus.timed_pop(gst::ClockTime::from_mseconds(20)) {
                if let gst::MessageView::Error(error) = message.view() {
                    panic!("playback error after reopen: {error:?}");
                }
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            position(&pipeline) >= 500,
            "reopened sink should play again, got {}",
            position(&pipeline)
        );
        pipeline.set_state(gst::State::Null).expect("close");
    }

    fn position(pipeline: &gst::Element) -> u64 {
        pipeline
            .query_position::<gst::ClockTime>()
            .map_or(0, |time| time.mseconds())
    }

    fn digest(bytes: &glib::Bytes) -> u64 {
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        bytes.as_ref().hash(&mut hasher);
        hasher.finish()
    }

    /// Return true when `wanted` arrives, false on a bus error or timeout.
    fn wait(
        pipeline: &gst::Element,
        timeout: Duration,
        wanted: impl Fn(&gst::Message) -> bool,
    ) -> bool {
        let bus = pipeline.bus().expect("bus");
        let end = Instant::now() + timeout;
        while Instant::now() < end {
            if let Some(message) = bus.timed_pop(gst::ClockTime::from_mseconds(20)) {
                if wanted(&message) {
                    return true;
                }
                if matches!(message.view(), gst::MessageView::Error(_)) {
                    return false;
                }
            }
        }
        false
    }
}
