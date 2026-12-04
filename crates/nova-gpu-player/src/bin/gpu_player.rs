#![forbid(unsafe_code)]
//! Minimal GPU-only player: decode worker + direct YUV upload + Fifo present.
//!
//! No fullscreen, display-mode, refresh or HDR changes are made. The window is
//! created at a fixed position/size and the swapchain follows its size.

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use nova_gpu_player::engine::{Command, Player, PlayerEvent, ReadyInfo};
use nova_gpu_player::pacing::{latest_due, summarize};
use nova_gpu_player::SurfaceRenderer;
use nova_playback::{PlaybackState, VideoFrame};
use winit::application::ApplicationHandler;
use winit::dpi::{PhysicalPosition, PhysicalSize};
use winit::event::{ElementState, KeyEvent, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::keyboard::{Key, NamedKey};
use winit::window::{Window, WindowId};

const TITLE: &str = "Nova GPU Player";
const MAX_PENDING_FRAMES: usize = 8;
const OCCLUDED_RETRY: Duration = Duration::from_millis(250);
const SKIPPED_RETRY: Duration = Duration::from_millis(8);

struct Args {
    path: String,
    seconds: f64,
    width: u32,
    height: u32,
    x: i32,
    y: i32,
}

struct App {
    args: Args,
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
    fn new(args: Args) -> Self {
        let name = Path::new(&args.path)
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("<file>")
            .to_owned();
        Self {
            args,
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
            refresh_hz: 180.0,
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

        if let Some(index) = latest_due(&self.pending, media_time, |frame| frame.pts) {
            let frame = self.pending.remove(index);
            self.pending.drain(..index);
            if let Some(frame) = frame {
                let Some(renderer) = self.renderer.as_mut() else {
                    return;
                };
                let upload_start = Instant::now();
                match renderer.upload_frame(&frame) {
                    Ok(()) => {
                        self.uploads.push(upload_start.elapsed());
                        self.current_pts = Some(frame.pts);
                        self.uploaded_frames += 1;
                    }
                    Err(error) => {
                        eprintln!("upload error: {error}");
                        return;
                    }
                }
            }
        }

        let Some(renderer) = self.renderer.as_mut() else {
            return;
        };
        let timing = match renderer.render() {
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
                    let info_print = format!(
                        "audio: {} ({} ch @ {} Hz){}",
                        info.device,
                        info.channels,
                        info.sample_rate,
                        if info.headless { " [headless]" } else { "" }
                    );
                    println!("{info_print}");
                    let playback = player.info();
                    println!(
                        "video: {}x{} {}  duration {}  audio {} ch @ {} Hz",
                        playback.video_size.map_or(0, |size| size.0),
                        playback.video_size.map_or(0, |size| size.1),
                        playback.video_codec.as_deref().unwrap_or("?"),
                        playback
                            .duration_seconds
                            .map(|seconds| format!("{seconds:.3} s"))
                            .unwrap_or_else(|| "unknown".into()),
                        playback.audio_channels,
                        playback.audio_sample_rate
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
            PlayerEvent::Ended => {}
            PlayerEvent::Error(message) => eprintln!("player error: {message}"),
        }
    }

    fn update_title(&mut self, window: &Window, media_time: f64) {
        // Two updates per second keep the OS title useful without per-frame
        // window-manager churn.
        let now = Instant::now();
        if self
            .last_title_update
            .is_some_and(|last| now.duration_since(last) < Duration::from_millis(500))
        {
            return;
        }
        self.last_title_update = Some(now);
        let state = if self.paused { "paused" } else { "playing" };
        let title = format!("{TITLE} — {} — {media_time:.2}s {state}", self.name);
        window.set_title(&title);
    }

    fn seek(&self, delta: f64) {
        let Some(player) = &self.player else {
            return;
        };
        let target = (player.media_time() + delta).max(0.0);
        if let Err(error) = player.send(Command::Seek(target)) {
            eprintln!("seek failed: {error}");
        }
    }

    fn toggle_pause(&mut self) {
        let Some(player) = &self.player else {
            return;
        };
        let command = if self.paused {
            Command::Play
        } else {
            Command::Pause
        };
        if let Err(error) = player.send(command) {
            eprintln!("transport failed: {error}");
        }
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
            println!(
                "adapter: {} ({}, driver {})",
                info.adapter, info.backend, info.driver
            );
            println!(
                "surface: {}x{} {:?}, present {:?}",
                info.surface_size.width, info.surface_size.height, info.format, info.present_mode
            );
            let stats = renderer.video_stats();
            println!(
                "video surface: {} uploads, {} plane rebuilds, {:.1} MB persistent",
                stats.frames_uploaded,
                stats.plane_rebuilds,
                stats.allocated_bytes() as f64 / (1024.0 * 1024.0)
            );
            let geometry = renderer.video_geometry();
            println!(
                "geometry: target {}x{} video {}x{} viewport ({:.1},{:.1}) {:.1}x{:.1} full={}",
                geometry.target.0,
                geometry.target.1,
                geometry.video.0,
                geometry.video.1,
                geometry.viewport.x,
                geometry.viewport.y,
                geometry.viewport.width,
                geometry.viewport.height,
                geometry.full
            );
        }
        if let Some(size) = self.monitor_size {
            println!(
                "monitor: {} ({}x{})",
                self.monitor_name.as_deref().unwrap_or("unnamed"),
                size.width,
                size.height
            );
        }
        match self.refresh_millihertz {
            Some(millihertz) => println!(
                "display refresh: {:.3} Hz (monitor reported {millihertz} mHz)",
                self.refresh_hz
            ),
            None => println!(
                "display refresh: {:.3} Hz (monitor did not report a rate)",
                self.refresh_hz
            ),
        }
        if let Some((x, y)) = self.window_origin {
            let (width, height) = self
                .renderer
                .as_ref()
                .map(|renderer| {
                    let size = renderer.info().surface_size;
                    (size.width, size.height)
                })
                .unwrap_or((self.args.width, self.args.height));
            println!("window: {width}x{height} at ({x}, {y}) borderless");
        }
        if let Some(ready) = self.ready.take() {
            println!(
                "audio: {} ({} ch @ {} Hz){}",
                ready.device,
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
        println!("interval p50: {:.3} ms", summary.p50.as_secs_f64() * 1000.0);
        println!("interval p99: {:.3} ms", summary.p99.as_secs_f64() * 1000.0);
        println!("interval max: {:.3} ms", summary.max.as_secs_f64() * 1000.0);
        println!(
            "late: {} (>1.5x {:.3} ms), dropped refresh slots: {}",
            summary.late,
            summary.expected.as_secs_f64() * 1500.0,
            summary.dropped
        );
        println!(
            "acquire p50/p99: {:.3} / {:.3} ms",
            acquire_p50.as_secs_f64() * 1000.0,
            acquire_p99.as_secs_f64() * 1000.0
        );
        println!(
            "upload p50/p99: {:.3} / {:.3} ms",
            upload_p50.as_secs_f64() * 1000.0,
            upload_p99.as_secs_f64() * 1000.0
        );
        println!(
            "submit+present p50/p99: {:.3} / {:.3} ms",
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
                "decode: p50 {:.2} ms, p99 {:.2} ms ({} samples, software HEVC)",
                decode.p50_us as f64 / 1000.0,
                decode.p99_us as f64 / 1000.0,
                decode.samples
            );
        }
        println!("display mode: unchanged (windowed, no fullscreen/resolution/HDR calls)");
    }
}

impl ApplicationHandler for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }
        // Borderless windowed at the requested client rectangle: the title bar
        // would make a 1920x1080 client larger than the DP-2 work area. This is
        // a normal top-level window; set_fullscreen is never called.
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
        let renderer = match SurfaceRenderer::new(window.clone()) {
            Ok(renderer) => renderer,
            Err(error) => {
                eprintln!("could not initialize GPU renderer: {error}");
                event_loop.exit();
                return;
            }
        };
        let info = renderer.info().clone();
        println!("{TITLE}");
        println!(
            "adapter: {} ({}, driver {})",
            info.adapter, info.backend, info.driver
        );
        println!(
            "surface: {}x{} {:?}, present {:?}",
            info.surface_size.width, info.surface_size.height, info.format, info.present_mode
        );

        let monitor = window.current_monitor();
        self.refresh_millihertz = monitor
            .as_ref()
            .and_then(|monitor| monitor.refresh_rate_millihertz());
        self.refresh_hz = self
            .refresh_millihertz
            .map(|millihertz| millihertz as f64 / 1000.0)
            .filter(|hz| hz.is_finite() && *hz > 0.0)
            .unwrap_or(180.0);
        self.monitor_name = monitor.as_ref().and_then(|monitor| monitor.name());
        self.monitor_size = monitor.as_ref().map(|monitor| monitor.size());
        self.window_origin = window
            .outer_position()
            .ok()
            .map(|position| (position.x, position.y));
        if let Some(size) = self.monitor_size {
            println!(
                "monitor: {} ({}x{})",
                self.monitor_name.as_deref().unwrap_or("unnamed"),
                size.width,
                size.height
            );
        }
        match self.refresh_millihertz {
            Some(millihertz) => println!(
                "display refresh: {:.3} Hz (monitor reported {millihertz} mHz)",
                self.refresh_hz
            ),
            None => println!(
                "display refresh: {:.3} Hz (monitor did not report a rate)",
                self.refresh_hz
            ),
        }

        let player = match Player::open(&self.args.path, self.refresh_hz) {
            Ok(player) => player,
            Err(error) => {
                eprintln!("could not open playback: {error}");
                event_loop.exit();
                return;
            }
        };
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
            } => match logical_key {
                Key::Named(NamedKey::Escape) => {
                    self.print_summary();
                    event_loop.exit();
                }
                Key::Named(NamedKey::Space) => self.toggle_pause(),
                Key::Named(NamedKey::ArrowLeft) => self.seek(-5.0),
                Key::Named(NamedKey::ArrowRight) => self.seek(5.0),
                _ => {}
            },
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

fn duration_stats(values: &[Duration]) -> (Duration, Duration, Duration) {
    if values.is_empty() {
        return (Duration::ZERO, Duration::ZERO, Duration::ZERO);
    }
    let mut sorted = values.to_vec();
    sorted.sort_unstable();
    let rank = |fraction: usize| sorted[sorted.len().saturating_sub(1) * fraction / 100];
    (rank(50), rank(99), *sorted.last().expect("non-empty"))
}

fn usage() -> &'static str {
    "usage: gpu_player <file> [--seconds N] [--width N] [--height N] [--x N] [--y N]\n\
     \n\
     Defaults: --seconds 10 --width 1920 --height 1080 --x 2560 --y 217\n\
     Windowed only: no fullscreen or display-mode changes are made.\n\
     Controls: Space play/pause, Left/Right seek 5 s, Esc close."
}

fn parse_args() -> Result<Args, String> {
    let mut args = Args {
        path: String::new(),
        seconds: 10.0,
        width: 1920,
        height: 1080,
        x: 2560,
        y: 217,
    };
    let mut path = None;
    let mut input = std::env::args().skip(1);
    while let Some(arg) = input.next() {
        match arg.as_str() {
            "--seconds" => {
                let value = input.next().ok_or("--seconds needs a value")?;
                let seconds: f64 = value
                    .parse()
                    .map_err(|_| format!("invalid --seconds value: {value}"))?;
                if !seconds.is_finite() || seconds <= 0.0 {
                    return Err("--seconds must be a positive finite number".into());
                }
                args.seconds = seconds;
            }
            "--width" => {
                let value = input.next().ok_or("--width needs a value")?;
                args.width = value
                    .parse()
                    .map_err(|_| format!("invalid --width value: {value}"))?;
            }
            "--height" => {
                let value = input.next().ok_or("--height needs a value")?;
                args.height = value
                    .parse()
                    .map_err(|_| format!("invalid --height value: {value}"))?;
            }
            "--x" => {
                let value = input.next().ok_or("--x needs a value")?;
                args.x = value
                    .parse()
                    .map_err(|_| format!("invalid --x value: {value}"))?;
            }
            "--y" => {
                let value = input.next().ok_or("--y needs a value")?;
                args.y = value
                    .parse()
                    .map_err(|_| format!("invalid --y value: {value}"))?;
            }
            "--help" | "-h" => return Err("help".into()),
            other if other.starts_with('-') => {
                return Err(format!("unknown argument: {other}"));
            }
            other => {
                if path.is_some() {
                    return Err(format!("unexpected extra file: {other}"));
                }
                path = Some(other.to_owned());
            }
        }
    }
    if args.width == 0 || args.height == 0 {
        return Err("window dimensions must be non-zero".into());
    }
    args.path = path.ok_or("missing media file")?;
    Ok(args)
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = match parse_args() {
        Ok(args) => args,
        Err(error) if error == "help" => {
            println!("{}", usage());
            return Ok(());
        }
        Err(error) => {
            eprintln!("error: {error}\n\n{}", usage());
            std::process::exit(2);
        }
    };

    let event_loop = EventLoop::new()?;
    event_loop.set_control_flow(ControlFlow::Wait);
    let mut app = App::new(args);
    event_loop.run_app(&mut app)?;
    println!("closed");
    Ok(())
}
