#![forbid(unsafe_code)]
//! GPU-native Nova player: multi-renderer (`WgpuHighQuality`, `WgpuFast`,
//! `D3D11Native`, `SoftwareFallback`), selectable scalers/dither/EQ/tone-map,
//! Windows 11 WASAPI Shared/Exclusive + real-time DSP, A-B loop, forward
//! frame-step, audio track switching, and MPV-style `Shift+I` telemetry HUD.

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use nova_engine::{DisplaySyncConfig, DisplaySyncPacer, RefreshRate};
use nova_gpu_player::cli::{parse_args_from, usage, CliArgs, CliOutcome};
use nova_gpu_player::controls::{ControlAction, ControlState, Hotkey};
use nova_gpu_player::engine::{Command, Player, PlayerEvent, PlayerOpenConfig, ReadyInfo};
use nova_gpu_player::hud::{format_hw_probe_report_with_display, HudSnapshot, HwProbeSummary};
use nova_gpu_player::hw_pipeline::{DecodeBackendStatus, HwDecodePipeline};
use nova_gpu_player::pacing::{latest_due, summarize};
use nova_gpu_player::power::{
    apply_profile_overrides, capture_hq_screenshot_png, evaluate_auto_profiles, is_remote_url,
    open_remote_media_session, redacted_display_name,
};
use nova_gpu_player::subtitle_overlay::SubtitleController;
use nova_gpu_player::{SurfaceOptions, SurfaceRenderer};
use nova_media::probe_media_info;
use nova_media_playback::MediaOpenOptions;
use nova_playback::{PlaybackState, VideoFrame};
use nova_render::{probe_primary_display, DisplayTimingInfo, RendererFactory};
use winit::application::ApplicationHandler;
use winit::dpi::{PhysicalPosition, PhysicalSize};
use winit::event::{ElementState, KeyEvent, Modifiers, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::keyboard::{Key, NamedKey};
use winit::window::{Window, WindowId};

const TITLE: &str = "Nova GPU Player";
const MAX_PENDING_FRAMES: usize = 8;
const OCCLUDED_RETRY: Duration = Duration::from_millis(250);
const SKIPPED_RETRY: Duration = Duration::from_millis(8);

struct App {
    args: CliArgs,
    controls: ControlState,
    modifiers: Modifiers,
    hw_caps: HwProbeSummary,
    display_timing: DisplayTimingInfo,
    hw_pipeline: HwDecodePipeline,
    display_sync_pacer: Option<DisplaySyncPacer>,
    subtitles: SubtitleController,
    last_frame: Option<VideoFrame>,
    screenshot_seq: u32,
    name: String,
    window: Option<Arc<Window>>,
    renderer: Option<SurfaceRenderer>,
    player: Option<Player>,
    ready: Option<ReadyInfo>,
    pending: std::collections::VecDeque<VideoFrame>,
    current_pts: Option<f64>,
    generation: u64,
    started: Option<Instant>,
    last_present: Option<Instant>,
    intervals: Vec<Duration>,
    acquires: Vec<Duration>,
    presents: Vec<Duration>,
    uploads: Vec<Duration>,
    presented_frames: u64,
    uploaded_frames: u64,
    refresh_hz: f64,
    refresh_millihertz: Option<u32>,
    monitor_name: Option<String>,
    monitor_size: Option<PhysicalSize<u32>>,
    window_origin: Option<(i32, i32)>,
    next_deadline: Option<Instant>,
    last_title_update: Option<Instant>,
    occluded: bool,
    paused: bool,
    summarized: bool,
}

impl App {
    fn new(args: CliArgs) -> Self {
        let name = args
            .path
            .as_deref()
            .map(redacted_display_name)
            .unwrap_or_else(|| "<file>".to_owned());
        let controls = ControlState::from_cli(&args);
        let hw_caps = HwProbeSummary::probe();
        let display_timing = probe_primary_display();
        let refresh_hz = display_timing.refresh_hz();
        let mut subtitles = SubtitleController::new();
        subtitles.set_delay_ms(args.subtitle_delay_ms);
        subtitles.set_hdr_luminance(
            display_timing.sdr_white_level_nits,
            display_timing.max_luminance_nits.max(250.0),
        );
        Self {
            args,
            controls,
            modifiers: Modifiers::default(),
            hw_caps,
            display_timing,
            hw_pipeline: HwDecodePipeline::disabled(None),
            display_sync_pacer: None,
            subtitles,
            last_frame: None,
            screenshot_seq: 0,
            name,
            window: None,
            renderer: None,
            player: None,
            ready: None,
            pending: std::collections::VecDeque::new(),
            current_pts: None,
            generation: 0,
            started: None,
            last_present: None,
            intervals: Vec::new(),
            acquires: Vec::new(),
            presents: Vec::new(),
            uploads: Vec::new(),
            presented_frames: 0,
            uploaded_frames: 0,
            refresh_hz,
            refresh_millihertz: None,
            monitor_name: None,
            monitor_size: None,
            window_origin: None,
            next_deadline: None,
            last_title_update: None,
            occluded: false,
            paused: false,
            summarized: false,
        }
    }

    fn build_hud_snapshot(&self, media_time: f64) -> Option<HudSnapshot> {
        if !self.controls.hud_visible {
            return None;
        }
        let renderer = self.renderer.as_ref()?;
        let player = self.player.as_ref()?;
        let info = player.info();
        let summary = summarize(&self.intervals, self.refresh_hz);
        let sync_speed = self
            .display_sync_pacer
            .as_ref()
            .map_or(1.0, |p| p.stats().active_speed_factor);
        Some(HudSnapshot {
            file_name: self.name.clone(),
            media_time,
            duration: info.duration_seconds,
            paused: self.paused,
            clock_mode: player.clock_mode(),
            video_codec: info.video_codec.clone(),
            video_size: info.video_size,
            audio_codec: info.audio_codec.clone(),
            active_audio_track: player.active_audio_track(),
            audio_track_count: info.audio_tracks.len(),
            render: renderer.telemetry(),
            achieved_fps: summary.achieved_fps(),
            display_refresh_hz: self.refresh_hz,
            tone_map: self.controls.tone_map,
            video_eq: self.controls.quality.video_eq,
            audio: player.audio_telemetry(),
            audio_delay_ms: self.controls.audio_delay_ms,
            eq_preset: self.controls.eq_preset,
            limiter_enabled: self.controls.limiter_enabled,
            replay_gain_enabled: self.controls.replay_gain_enabled,
            ab_loop: self.controls.ab_loop,
            hw_caps: self.hw_caps.clone(),
            decode_status: self.hw_pipeline.status().clone(),
            display_timing: self.display_timing.clone(),
            present_policy: self.controls.present_mode,
            display_sync_enabled: self.controls.display_sync,
            display_sync_speed: sync_speed,
            cas_sharpness: self.controls.cas_sharpness,
            deinterlace: self.controls.deinterlace,
            custom_shader_count: renderer.custom_shader_count(),
            subtitle_status: self.subtitles.hud_summary(),
            matched_profiles: self.controls.matched_profiles.clone(),
            keymap_preset: self.controls.keymap_preset,
            osd_status: self.controls.last_status.clone(),
        })
    }

    fn redraw(&mut self, event_loop: &ActiveEventLoop) {
        let Some(window) = self.window.clone() else {
            return;
        };
        if self.occluded {
            self.next_deadline = Some(Instant::now() + OCCLUDED_RETRY);
            return;
        }

        let mut events = Vec::new();
        let Some(media_time) = self.player.as_ref().map(|player| {
            while let Some(event) = player.try_recv() {
                events.push(event);
            }
            player.media_time()
        }) else {
            return;
        };
        for event in events {
            self.handle_event(event);
        }

        // When paused (e.g. after '.' frame-step), present newly arrived frame immediately.
        let frame_to_upload = if self.paused {
            self.pending.pop_back().inspect(|_| self.pending.clear())
        } else if let Some(index) = latest_due(&self.pending, media_time, |frame| frame.pts) {
            let frame = self.pending.remove(index);
            self.pending.drain(..index);
            frame
        } else {
            None
        };

        if let Some(frame) = frame_to_upload {
            let Some(renderer) = self.renderer.as_mut() else {
                return;
            };
            let upload_start = Instant::now();
            match renderer.upload_frame(&frame) {
                Ok(()) => {
                    self.uploads.push(upload_start.elapsed());
                    self.current_pts = Some(frame.pts);
                    self.uploaded_frames += 1;
                    self.last_frame = Some(frame);
                }
                Err(error) => {
                    eprintln!("upload error: {error}");
                    return;
                }
            }
        }

        let hud_snapshot = self.build_hud_snapshot(media_time);
        let (surf_w, surf_h) = self
            .renderer
            .as_ref()
            .map(|r| (r.info().surface_size.width, r.info().surface_size.height))
            .unwrap_or((self.args.width, self.args.height));
        let sub_frame = self
            .subtitles
            .compose_at(media_time, surf_w, surf_h)
            .cloned();
        let Some(renderer) = self.renderer.as_mut() else {
            return;
        };
        let timing = match renderer.render_with_overlays(sub_frame.as_ref(), hud_snapshot.as_ref())
        {
            Ok(timing) => timing,
            Err(error) => {
                eprintln!("render error: {error}");
                self.print_summary();
                event_loop.exit();
                return;
            }
        };
        if !timing.presented {
            self.next_deadline = Some(Instant::now() + SKIPPED_RETRY);
            return;
        }

        let now = Instant::now();
        if self.started.is_none() {
            self.started = Some(now);
        }
        self.presented_frames += 1;
        self.acquires.push(timing.acquire);
        self.presents.push(timing.present);
        if let Some(previous) = self.last_present {
            self.intervals.push(now.duration_since(previous));
        }
        self.last_present = Some(now);
        self.update_title(&window, media_time);

        if now.duration_since(self.started.expect("started above"))
            >= Duration::from_secs_f64(self.args.seconds)
        {
            self.print_summary();
            event_loop.exit();
            return;
        }
        self.next_deadline = None;
        window.request_redraw();
    }

    fn handle_event(&mut self, event: PlayerEvent) {
        match event {
            PlayerEvent::Ready(info) => {
                if let Some(player) = &self.player {
                    println!(
                        "audio: {} [{}] ({} ch @ {} Hz){}",
                        info.device,
                        info.audio_mode,
                        info.channels,
                        info.sample_rate,
                        if info.headless { " [headless]" } else { "" }
                    );
                    let playback = player.info();
                    println!(
                        "video: {}x{} {}  duration {}  audio {} ch @ {} Hz ({} tracks)",
                        playback.video_size.map_or(0, |size| size.0),
                        playback.video_size.map_or(0, |size| size.1),
                        playback.video_codec.as_deref().unwrap_or("none"),
                        playback
                            .duration_seconds
                            .map(|seconds| format!("{seconds:.3} s"))
                            .unwrap_or_else(|| "unknown".into()),
                        playback.audio_channels,
                        playback.audio_sample_rate,
                        playback.audio_tracks.len(),
                    );
                }
                self.ready = Some(info);
            }
            PlayerEvent::Frame { frame, generation } => {
                if generation != self.generation {
                    self.generation = generation;
                    self.pending.clear();
                    self.current_pts = None;
                }
                self.pending.push_back(frame);
                while self.pending.len() > MAX_PENDING_FRAMES {
                    self.pending.pop_front();
                }
            }
            PlayerEvent::Seeked(generation) => {
                self.generation = generation;
                self.pending.clear();
                self.current_pts = None;
            }
            PlayerEvent::State(state) => {
                self.paused = matches!(state, PlaybackState::Paused);
            }
            PlayerEvent::AudioTrackChanged(id) => {
                self.controls.last_status = Some(format!("Audio track: #{id}"));
            }
            PlayerEvent::AbLoopWrapped(start) => {
                self.controls.last_status = Some(format!("A-B loop wrapped -> {start:.2}s"));
            }
            PlayerEvent::Ended => {}
            PlayerEvent::Error(message) => eprintln!("player error: {message}"),
        }
    }

    fn dispatch_action(&mut self, action: ControlAction, event_loop: &ActiveEventLoop) {
        match action {
            ControlAction::None => {}
            ControlAction::Quit => {
                self.print_summary();
                event_loop.exit();
            }
            ControlAction::TogglePause => {
                if let Some(player) = &self.player {
                    let cmd = if self.paused {
                        Command::Play
                    } else {
                        Command::Pause
                    };
                    if let Err(error) = player.send(cmd) {
                        eprintln!("transport failed: {error}");
                    }
                }
            }
            ControlAction::SeekRelative(delta) => {
                if let Some(player) = &self.player {
                    let target = (player.media_time() + delta).max(0.0);
                    if let Err(error) = player.send(Command::Seek(target)) {
                        eprintln!("seek failed: {error}");
                    }
                }
            }
            ControlAction::SeekAbsolute(target) => {
                if let Some(player) = &self.player {
                    if let Err(error) = player.send(Command::Seek(target.max(0.0))) {
                        eprintln!("seek failed: {error}");
                    }
                }
            }
            ControlAction::StepForward => {
                if let Some(player) = &self.player {
                    let _ = player.send(Command::StepForward);
                }
            }
            ControlAction::ToggleHud(_) => {}
            ControlAction::SwitchRenderer(kind) => {
                if let Some(renderer) = self.renderer.as_mut() {
                    match renderer.switch_renderer(kind) {
                        Ok(active) => {
                            self.controls.renderer = active;
                            self.controls.last_status =
                                Some(format!("Renderer: {}", active.name()));
                        }
                        Err(error) => {
                            self.controls.last_status =
                                Some(format!("Renderer switch failed: {error}"));
                        }
                    }
                }
            }
            ControlAction::UpdateQuality(quality) => {
                if let Some(renderer) = self.renderer.as_mut() {
                    if let Err(error) = renderer.set_quality(quality) {
                        self.controls.last_status = Some(format!("Quality error: {error}"));
                    }
                }
            }
            ControlAction::UpdateToneMap(_) => {}
            ControlAction::UpdateCas(sharpness) => {
                if let Some(renderer) = self.renderer.as_mut() {
                    renderer.set_cas_sharpness(sharpness);
                }
            }
            ControlAction::UpdateDeinterlace(mode) => {
                if let Some(renderer) = self.renderer.as_mut() {
                    renderer.set_deinterlace(mode);
                }
            }
            ControlAction::ToggleSubtitles(visible) => {
                self.subtitles.set_visible(visible);
            }
            ControlAction::CycleSubtitleTrack => {
                let next = self.subtitles.cycle_primary_track();
                self.controls.last_status = Some(match next {
                    Some(label) => format!("Subtitle track: {label}"),
                    None => "Subtitles: off".into(),
                });
            }
            ControlAction::SetSubtitleDelay(ms) => {
                self.subtitles.set_delay_ms(ms);
            }
            ControlAction::ScreenshotRendered | ControlAction::ScreenshotSource => {
                let include_post = matches!(action, ControlAction::ScreenshotRendered);
                self.capture_screenshot(include_post);
            }
            ControlAction::ApplyDsp => {
                if let Some(player) = &self.player {
                    let dsp = player.dsp();
                    self.controls.apply_dsp(&dsp);
                }
            }
            ControlAction::SetAbLoop(ab) => {
                if let Some(player) = &self.player {
                    let _ = player.send(Command::SetAbLoop(ab.start, ab.end));
                }
            }
            ControlAction::ClearAbLoop => {
                if let Some(player) = &self.player {
                    let _ = player.send(Command::ClearAbLoop);
                }
            }
            ControlAction::MarkAbPointA(_) => {}
            ControlAction::CycleAudioTrack => {
                if let Some(player) = &self.player {
                    let _ = player.send(Command::CycleAudioTrack);
                }
            }
            ControlAction::SetVolume(vol) => {
                if let Some(player) = &self.player {
                    let _ = player.send(Command::SetVolume(vol));
                }
            }
            ControlAction::SetMute(muted) => {
                if let Some(player) = &self.player {
                    let _ = player.send(Command::SetMute(muted));
                }
            }
        }
    }

    fn capture_screenshot(&mut self, include_post: bool) {
        let Some(frame) = &self.last_frame else {
            self.controls.last_status = Some("Screenshot skipped: no frame yet".into());
            return;
        };
        let Some(renderer) = &self.renderer else {
            return;
        };
        self.screenshot_seq = self.screenshot_seq.wrapping_add(1);
        let tag = if include_post { "rendered" } else { "source" };
        let path = format!("nova_screenshot_{tag}_{:04}.png", self.screenshot_seq);
        let size = (
            renderer.info().surface_size.width,
            renderer.info().surface_size.height,
        );
        match capture_hq_screenshot_png(
            renderer.device(),
            renderer.queue(),
            frame,
            self.controls.quality,
            self.controls.cas_sharpness,
            self.controls.deinterlace,
            include_post,
            size,
            &path,
        ) {
            Ok((w, h)) => {
                self.controls.last_status = Some(format!("Saved {path} ({w}x{h})"));
            }
            Err(err) => {
                self.controls.last_status = Some(format!("Screenshot failed: {err}"));
            }
        }
    }

    fn update_title(&mut self, window: &Window, media_time: f64) {
        let now = Instant::now();
        if self
            .last_title_update
            .is_some_and(|last| now.duration_since(last) < Duration::from_millis(500))
        {
            return;
        }
        self.last_title_update = Some(now);
        let state = if self.paused { "paused" } else { "playing" };
        let renderer_name = self
            .renderer
            .as_ref()
            .map(|r| r.active_renderer_kind().name())
            .unwrap_or("unknown");
        let title = format!(
            "{TITLE} — {} — {media_time:.2}s {state} [{renderer_name}]",
            self.name
        );
        window.set_title(&title);
    }

    fn print_summary(&mut self) {
        if self.summarized {
            return;
        }
        self.summarized = true;
        let summary = summarize(&self.intervals, self.refresh_hz);
        let wall = self
            .last_present
            .zip(self.started)
            .map(|(last, start)| last.duration_since(start))
            .unwrap_or_default();
        let (acquire_p50, acquire_p99, _) = duration_stats(&self.acquires);
        let (present_p50, present_p99, _) = duration_stats(&self.presents);
        let (upload_p50, upload_p99, _) = duration_stats(&self.uploads);

        println!();
        println!("--- nova-gpu-player summary ---");
        if let Some(renderer) = &self.renderer {
            let info = renderer.info();
            let t = renderer.telemetry();
            println!(
                "adapter: {} ({}, driver {})",
                info.adapter, info.backend, info.driver
            );
            println!(
                "renderer: {}  scaler={}  dither={}  present={:?}",
                t.renderer.name(),
                t.scaler.name(),
                t.dither.name(),
                info.present_mode
            );
            let stats = renderer.video_stats();
            println!(
                "video surface: {} uploads, {} plane rebuilds, {:.1} MB persistent",
                stats.frames_uploaded,
                stats.plane_rebuilds,
                stats.allocated_bytes() as f64 / (1024.0 * 1024.0)
            );
        }
        println!(
            "hwdecode ({}): {}",
            self.hw_caps.adapter,
            self.hw_caps.codec_summary()
        );
        if let Some(ready) = self.ready.take() {
            println!(
                "audio: {} [{}] ({} ch @ {} Hz){}",
                ready.device,
                ready.audio_mode,
                ready.channels,
                ready.sample_rate,
                if ready.headless { " [headless]" } else { "" }
            );
        }
        println!("file: {}", self.name);
        println!("run: {:.3} s", wall.as_secs_f64());
        println!(
            "presented: {} frames, {:.2} fps",
            self.presented_frames,
            summary.achieved_fps()
        );
        println!(
            "interval p50/p99/max: {:.3} / {:.3} / {:.3} ms",
            summary.p50.as_secs_f64() * 1000.0,
            summary.p99.as_secs_f64() * 1000.0,
            summary.max.as_secs_f64() * 1000.0,
        );
        println!(
            "acquire p50/p99: {:.3} / {:.3} ms | upload p50/p99: {:.3} / {:.3} ms | present p50/p99: {:.3} / {:.3} ms",
            acquire_p50.as_secs_f64() * 1000.0,
            acquire_p99.as_secs_f64() * 1000.0,
            upload_p50.as_secs_f64() * 1000.0,
            upload_p99.as_secs_f64() * 1000.0,
            present_p50.as_secs_f64() * 1000.0,
            present_p99.as_secs_f64() * 1000.0
        );
        if let Some(player) = &self.player {
            let counters = player.counters();
            let decode = player.decode_stats();
            println!(
                "frames: uploaded {}, worker sent {}, dropped {}, late {}, superseded {}, selected {}, decoded {}",
                self.uploaded_frames,
                counters.sent,
                counters.dropped,
                counters.late,
                counters.superseded,
                counters.selected,
                counters.media_frames,
            );
            println!(
                "decode: p50 {:.2} ms, p99 {:.2} ms ({} samples)",
                decode.p50_us as f64 / 1000.0,
                decode.p99_us as f64 / 1000.0,
                decode.samples
            );
        }
    }
}

impl ApplicationHandler for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }
        let attributes = Window::default_attributes()
            .with_title(TITLE)
            .with_inner_size(PhysicalSize::new(self.args.width, self.args.height))
            .with_position(PhysicalPosition::new(self.args.x, self.args.y))
            .with_decorations(false)
            .with_resizable(true);
        let window = match event_loop.create_window(attributes) {
            Ok(window) => Arc::new(window),
            Err(error) => {
                eprintln!("could not create window: {error}");
                event_loop.exit();
                return;
            }
        };
        let path = self.args.path.as_deref().unwrap_or("");
        let mut probed_fps: Option<f64> = None;
        if is_remote_url(path) {
            if let Err(err) = open_remote_media_session(path) {
                eprintln!("remote stream probe notice: {err}");
            }
        } else if !path.is_empty() {
            if let Ok(info) = probe_media_info(path) {
                probed_fps = info.video_streams.first().and_then(|v| v.fps);
                if self.controls.auto_profiles_enabled {
                    let ext = Path::new(path)
                        .extension()
                        .and_then(|e| e.to_str())
                        .unwrap_or("");
                    let eval = evaluate_auto_profiles(&info, false, ext);
                    self.controls.matched_profiles = eval.matched_profiles;
                    let _ = apply_profile_overrides(&mut self.controls, &eval.overrides);
                }
            }
        }

        let renderer = match SurfaceRenderer::with_options(
            window.clone(),
            SurfaceOptions {
                preferred_renderer: self.controls.renderer,
                quality: self.controls.quality,
                present_policy: self.controls.present_mode,
                supports_vrr_tearing: self.display_timing.vrr_tearing_supported,
                cas_sharpness: self.controls.cas_sharpness,
                deinterlace: self.controls.deinterlace,
                custom_shaders: self.args.custom_shaders.clone(),
            },
        ) {
            Ok(renderer) => renderer,
            Err(error) => {
                eprintln!("could not initialize GPU renderer: {error}");
                event_loop.exit();
                return;
            }
        };
        self.controls.renderer = renderer.active_renderer_kind();
        let info = renderer.info().clone();
        println!("{TITLE}");
        println!(
            "adapter: {} ({}, driver {})",
            info.adapter, info.backend, info.driver
        );
        println!(
            "renderer: {}  scaler={}  dither={}  present={:?} ({})  surface={}x{} {:?}",
            renderer.active_renderer_kind().name(),
            self.controls.quality.scaler.name(),
            self.controls.quality.dither.name(),
            info.present_mode,
            self.controls.present_mode.name(),
            info.surface_size.width,
            info.surface_size.height,
            info.format,
        );
        println!(
            "display: {} {}x{} @ {:.3} Hz ({}/{})  HDR={} (active={})  SDR-white={:.0} nits  VRR={}",
            self.display_timing.display_name,
            self.display_timing.width,
            self.display_timing.height,
            self.display_timing.refresh_hz(),
            self.display_timing.refresh_num,
            self.display_timing.refresh_den,
            self.display_timing.hdr_supported,
            self.display_timing.hdr_active,
            self.display_timing.sdr_white_level_nits,
            self.display_timing.vrr_tearing_supported,
        );

        let monitor = window.current_monitor();
        self.refresh_millihertz = monitor
            .as_ref()
            .and_then(|monitor| monitor.refresh_rate_millihertz());
        self.refresh_hz = self.display_timing.refresh_hz();
        self.monitor_name = monitor.as_ref().and_then(|monitor| monitor.name());
        self.monitor_size = monitor.as_ref().map(|monitor| monitor.size());
        self.window_origin = window
            .outer_position()
            .ok()
            .map(|position| (position.x, position.y));

        if self.controls.display_sync {
            if let (Some(disp_rate), Some(vid_rate)) = (
                RefreshRate::new(
                    self.display_timing.refresh_num,
                    self.display_timing.refresh_den,
                ),
                RefreshRate::from_f64(probed_fps.unwrap_or(23.976)),
            ) {
                self.display_sync_pacer =
                    DisplaySyncPacer::new(disp_rate, vid_rate, DisplaySyncConfig::default());
            }
        }

        // Load explicit `--sub` files and auto-discover local sidecar subtitles.
        for sub_path in &self.args.subtitle_paths {
            if let Err(err) = self.subtitles.load_file(sub_path) {
                eprintln!("subtitle load error: {err}");
            }
        }
        if !is_remote_url(path) && !path.is_empty() {
            let _ = self.subtitles.discover_for_media(path);
        }

        let mut open_cfg = PlayerOpenConfig::default_for_refresh(self.refresh_hz);
        open_cfg.audio_mode = self.controls.audio_mode;
        open_cfg.open_options = if self.args.no_audio {
            MediaOpenOptions::audio_disabled()
        } else if self.args.audio_only {
            MediaOpenOptions::audio_only()
        } else {
            MediaOpenOptions::default()
        };
        self.controls.apply_dsp(&open_cfg.dsp);

        let player = match Player::open_with_config(path, open_cfg) {
            Ok(player) => player,
            Err(error) => {
                eprintln!("could not open playback: {error}");
                event_loop.exit();
                return;
            }
        };
        let pinfo = player.info();
        let (vw, vh) = pinfo.video_size.unwrap_or((1920, 1080));
        self.hw_pipeline = HwDecodePipeline::open_for_stream(
            self.controls.hwdecode,
            pinfo.video_codec.as_deref(),
            vw,
            vh,
            None,
            renderer.device(),
            renderer.queue(),
        );
        let _ = DecodeBackendStatus::default();
        println!("decode path: {}", self.hw_pipeline.hud_label());
        println!("decode worker: started");
        self.renderer = Some(renderer);
        self.player = Some(player);
        self.window = Some(window.clone());
        window.focus_window();
        window.request_redraw();
        event_loop.set_control_flow(ControlFlow::Wait);
    }

    fn window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        window_id: WindowId,
        event: WindowEvent,
    ) {
        let Some(window) = self.window.clone() else {
            return;
        };
        if window_id != window.id() {
            return;
        }
        match event {
            WindowEvent::CloseRequested | WindowEvent::Destroyed => {
                self.print_summary();
                event_loop.exit();
            }
            WindowEvent::ModifiersChanged(modifiers) => {
                self.modifiers = modifiers;
            }
            WindowEvent::Resized(size) => {
                if let Some(renderer) = self.renderer.as_mut() {
                    renderer.resize(size);
                }
                window.request_redraw();
            }
            WindowEvent::Occluded(occluded) => {
                self.occluded = occluded;
                if occluded {
                    self.next_deadline = Some(Instant::now() + OCCLUDED_RETRY);
                } else {
                    self.next_deadline = None;
                    window.request_redraw();
                }
            }
            WindowEvent::KeyboardInput {
                event:
                    KeyEvent {
                        logical_key,
                        state: ElementState::Pressed,
                        repeat: false,
                        ..
                    },
                ..
            } => {
                let shift = self.modifiers.state().shift_key();
                if let Some(hotkey) = translate_key(&logical_key, shift) {
                    let media_time = self.player.as_ref().map_or(0.0, Player::media_time);
                    let action = self.controls.handle_hotkey(hotkey, media_time, self.paused);
                    self.dispatch_action(action, event_loop);
                    window.request_redraw();
                }
            }
            WindowEvent::RedrawRequested => self.redraw(event_loop),
            _ => {}
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        let Some(deadline) = self.next_deadline else {
            return;
        };
        let now = Instant::now();
        if now >= deadline {
            self.next_deadline = None;
            event_loop.set_control_flow(ControlFlow::Wait);
            if let Some(window) = &self.window {
                window.request_redraw();
            }
        } else {
            event_loop.set_control_flow(ControlFlow::WaitUntil(deadline));
        }
    }
}

fn translate_key(key: &Key, shift: bool) -> Option<Hotkey> {
    match key {
        Key::Named(NamedKey::Escape) => Some(Hotkey::Escape),
        Key::Named(NamedKey::Space) => Some(Hotkey::Space),
        Key::Named(NamedKey::ArrowLeft) => Some(Hotkey::ArrowLeft),
        Key::Named(NamedKey::ArrowRight) => Some(Hotkey::ArrowRight),
        Key::Named(NamedKey::ArrowUp) => Some(Hotkey::ArrowUp),
        Key::Named(NamedKey::ArrowDown) => Some(Hotkey::ArrowDown),
        Key::Named(NamedKey::Backspace) => Some(Hotkey::Backspace),
        Key::Named(NamedKey::F5) => Some(Hotkey::F5 { shift }),
        Key::Character(text) => text.chars().next().map(|ch| Hotkey::Char { ch, shift }),
        _ => None,
    }
}

fn duration_stats(values: &[Duration]) -> (Duration, Duration, Duration) {
    if values.is_empty() {
        return (Duration::ZERO, Duration::ZERO, Duration::ZERO);
    }
    let mut sorted = values.to_vec();
    sorted.sort_unstable();
    let rank = |fraction: usize| sorted[sorted.len().saturating_sub(1) * fraction / 100];
    (rank(50), rank(99), *sorted.last().expect("non-empty"))
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = match parse_args_from(std::env::args().skip(1)) {
        Ok(args) => args,
        Err(CliOutcome::Help) => {
            println!("{}", usage());
            return Ok(());
        }
        Err(CliOutcome::Error(error)) => {
            eprintln!("error: {error}\n\n{}", usage());
            std::process::exit(2);
        }
    };

    if args.probe_hw {
        let hw = HwProbeSummary::probe();
        let display = probe_primary_display();
        let renderers = RendererFactory::probe_all();
        print!(
            "{}",
            format_hw_probe_report_with_display(&hw, &renderers, &display)
        );
        return Ok(());
    }

    let event_loop = EventLoop::new()?;
    event_loop.set_control_flow(ControlFlow::Wait);
    let mut app = App::new(args);
    event_loop.run_app(&mut app)?;
    println!("closed");
    Ok(())
}
