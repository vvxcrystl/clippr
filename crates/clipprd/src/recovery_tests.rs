//! Faults enter through real GStreamer elements; requests use the production actor.
//! Synthetic software capture never opens the session portal or an audio device.
use super::*;
use gstreamer::{self as gst, prelude::*};

struct Recorder {
    tx: mpsc::Sender<Message>,
    events: broadcast::Receiver<Event>,
    actor: JoinHandle<Result<&'static str>>,
}

impl Recorder {
    async fn start() -> (Self, gst::Pipeline) {
        gst::init().unwrap();
        let mut config = Config::default();
        config.video.encoder = EncoderPref::Software;
        config.video.resolution = clippr_core::config::Resolution::P720;
        config.video.fps = 10;
        config.audio.capture_mic = true;
        let (tx, mut rx) = mpsc::channel(64);
        let (capture_tx, mut capture_rx) = mpsc::unbounded_channel();
        let (events, event_rx) = broadcast::channel(64);
        let ring = Arc::new(Mutex::new(ring::Ring::new(config.buffer_secs())));
        let lifecycle = Arc::new(tokio::sync::Mutex::new(()));
        let worker_config = config.clone();
        let worker_ring = ring.clone();
        let worker_events = capture_tx.clone();
        let guard = lifecycle.clone().lock_owned().await;
        let capture = recovery::media_worker(guard, CAPTURE_TIMEOUT, move |guard| {
            capture::build(
                &worker_config,
                None,
                true,
                true,
                worker_ring,
                worker_events,
                1,
                guard,
            )
            .map_err(|error| SetupError::Capture {
                error,
                hardware: false,
            })
        })
        .await
        .unwrap();
        let pipeline = capture.pipeline.clone();
        let mut daemon = Daemon {
            config,
            ring,
            capture: Some(capture),
            capture_lifecycle: lifecycle,
            setup: None,
            hotkeys: None,
            overlay: None,
            kwin: None,
            events,
            tx: tx.clone(),
            capture_tx,
            state: CaptureState::Starting,
            error: None,
            paused: false,
            test: true,
            software: true,
            generation: 1,
            failures: 0,
            recording_since: None,
            retry: None,
            watchdog: Some(Instant::now() + CAPTURE_TIMEOUT),
            saves: 0,
        };
        let actor = tokio::spawn(async move {
            let result = capture_loop(&mut daemon, &mut rx, &mut capture_rx).await;
            daemon.stop_capture();
            let _guard =
                tokio::time::timeout(Duration::from_secs(5), daemon.capture_lifecycle.lock())
                    .await
                    .unwrap();
            result
        });
        let mut recorder = Self {
            tx,
            events: event_rx,
            actor,
        };
        recorder.wait_for(CaptureState::Recording).await;
        (recorder, pipeline)
    }

    async fn request(&self, req: Request) -> Response {
        let (reply, response) = oneshot::channel();
        self.tx
            .send(Message::Request(Box::new(req), reply))
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(1), response)
            .await
            .unwrap()
            .unwrap()
    }

    async fn wait_for(&mut self, expected: CaptureState) -> Status {
        tokio::time::timeout(Duration::from_secs(25), async {
            loop {
                if let Event::StatusChanged { status } = self.events.recv().await.unwrap() {
                    if status.state == expected {
                        return status;
                    }
                }
            }
        })
        .await
        .unwrap()
    }

    async fn stop(self) {
        self.tx.send(Message::Shutdown("test quit")).await.unwrap();
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(5), self.actor)
                .await
                .unwrap()
                .unwrap()
                .unwrap(),
            "test quit"
        );
    }
}

#[tokio::test(flavor = "current_thread")]
async fn pipewire_io_error_retries_without_stopping_the_actor() {
    let (mut recorder, pipeline) = Recorder::start().await;
    pipeline
        .post_message(
            gst::message::Error::builder(gst::ResourceError::Read, "injected PipeWire I/O error")
                .src(&pipeline)
                .build(),
        )
        .unwrap();
    drop(pipeline);
    let status = recorder.wait_for(CaptureState::Error).await;
    assert!(status
        .last_error
        .unwrap()
        .contains("injected PipeWire I/O error"));
    assert!(matches!(
        recorder.request(Request::Status).await,
        Response::Status { .. }
    ));
    recorder.wait_for(CaptureState::Recording).await;
    assert!(matches!(
        recorder.request(Request::SetPaused { paused: true }).await,
        Response::Ok
    ));
    let Response::Status { status } = recorder.request(Request::Status).await else {
        panic!("status reply")
    };
    assert_eq!(status.state, CaptureState::Paused);
    recorder.stop().await;
}

#[tokio::test(flavor = "current_thread")]
async fn stalled_audio_is_detected_even_while_video_continues() {
    let (mut recorder, pipeline) = Recorder::start().await;
    let pad = pipeline
        .by_name("audio0")
        .unwrap()
        .static_pad("sink")
        .unwrap();
    pad.add_probe(gst::PadProbeType::BUFFER, |_, _| gst::PadProbeReturn::Drop);
    // The source remains connected and posts no error. Only packet progress can
    // reveal this fault, including when all other encoders continue producing.
    let status = recorder.wait_for(CaptureState::Error).await;
    assert!(status.last_error.unwrap().contains("stopped producing"));
    assert!(matches!(
        recorder.request(Request::Status).await,
        Response::Status { .. }
    ));
    drop(pad);
    drop(pipeline);
    recorder.wait_for(CaptureState::Recording).await;
    recorder.stop().await;
}
