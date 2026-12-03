#![forbid(unsafe_code)]
//! Manual GPU probe: 1080p YUV frames, WGSL color conversion, GPU blend,
//! display-paced present loop with interval statistics.

use std::sync::Arc;
use std::time::{Duration, Instant};

use nova_render::gpu::{OverlayStats, Renderer, RendererInfo};
use nova_render::schedule::{self, SOURCE_FPS};
use winit::application::ApplicationHandler;
use winit::dpi::PhysicalSize;
use winit::event::WindowEvent;
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::window::{Window, WindowId};

const WINDOW_WIDTH: u32 = 1920;
const WINDOW_HEIGHT: u32 = 1080;
/// Wake this often while occluded, so a missing un-occlude event cannot stall
/// the probe forever. This is a retry, not redraw-as-fast-as-possible.
const OCCLUDED_RETRY: Duration = Duration::from_millis(250);

struct Args {
    seconds: f64,
    present_mode: wgpu::PresentMode,
    help: bool,
}

struct Probe {
    args: Args,
    window: Option<Arc<Window>>,
    renderer: Option<Renderer>,
    info: Option<RendererInfo>,
    refresh_hz: f64,
    refresh_millihertz: Option<u32>,
    monitor_name: Option<String>,
    monitor_size: Option<PhysicalSize<u32>>,
    started: Option<Instant>,
    last_present: Option<Instant>,
    presented_frames: usize,
    intervals: Vec<Duration>,
    acquires: Vec<Duration>,
    presents: Vec<Duration>,
    last_report: Option<Instant>,
    next_deadline: Option<Instant>,
}

impl Probe {
    fn new(args: Args) -> Self {
        Self {
            args,
            window: None,
            renderer: None,
            info: None,
            refresh_hz: 60.0,
            refresh_millihertz: None,
            monitor_name: None,
            monitor_size: None,
            started: None,
            last_present: None,
            presented_frames: 0,
            intervals: Vec::new(),
            acquires: Vec::new(),
            presents: Vec::new(),
            last_report: None,
            next_deadline: None,
        }
    }

    fn redraw(&mut self, event_loop: &ActiveEventLoop) {
        let Some(window) = self.window.clone() else {
            return;
        };
        let Some(renderer) = self.renderer.as_mut() else {
            return;
        };

        let elapsed = self
            .started
            .map(|start| start.elapsed())
            .unwrap_or_default();
        let source = schedule::source_frame(elapsed, SOURCE_FPS);
        let summary = schedule::summarize(&self.intervals, self.refresh_hz);
        let adapter = self
            .info
            .as_ref()
            .map(|info| info.adapter.clone())
            .unwrap_or_default();
        let overlay = OverlayStats {
            elapsed,
            fps: summary.achieved_fps,
            summary,
            blend: source.blend,
            source_index: source.index,
            present_mode: present_mode_name(self.args.present_mode),
            refresh_hz: self.refresh_hz,
            adapter,
        };

        match renderer.render(&window, source.blend, &overlay) {
            Ok(timing) if timing.presented => {
                let now = Instant::now();
                self.record(now, timing.acquire, timing.present);
                self.progress(now);
                if now.duration_since(self.started.expect("started on first present"))
                    >= Duration::from_secs_f64(self.args.seconds)
                {
                    self.print_summary();
                    event_loop.exit();
                    return;
                }
                self.schedule_next(event_loop, now);
            }
            Ok(_) => {
                // A skipped frame means wait a real interval, never redraw
                // immediately. Occlusion uses a slower fixed retry; timeouts
                // use bounded exponential backoff.
                let delay = if renderer.is_occluded() {
                    OCCLUDED_RETRY
                } else {
                    let backoff = renderer.last_backoff();
                    if backoff.is_zero() {
                        Duration::from_millis(16)
                    } else {
                        backoff
                    }
                };
                let deadline = Instant::now() + delay;
                self.next_deadline = Some(deadline);
                event_loop.set_control_flow(ControlFlow::WaitUntil(deadline));
            }
            Err(error) => {
                eprintln!("render error: {error}");
                event_loop.exit();
            }
        }
    }

    fn record(&mut self, now: Instant, acquire: Duration, present: Duration) {
        if self.started.is_none() {
            self.started = Some(now);
            self.last_report = Some(now);
        }
        self.presented_frames += 1;
        self.acquires.push(acquire);
        self.presents.push(present);
        if let Some(previous) = self.last_present {
            self.intervals.push(now.duration_since(previous));
        }
        self.last_present = Some(now);
    }

    fn progress(&mut self, now: Instant) {
        let Some(started) = self.started else {
            return;
        };
        let Some(last_report) = self.last_report else {
            return;
        };
        if now.duration_since(last_report) < Duration::from_secs(1) {
            return;
        }
        self.last_report = Some(now);
        let summary = schedule::summarize(&self.intervals, self.refresh_hz);
        println!(
            "t={:5.1}s frames={:5} fps={:7.2} p50={:6.3}ms p99={:6.3}ms late={} dropped={}",
            now.duration_since(started).as_secs_f64(),
            self.presented_frames,
            summary.achieved_fps,
            millis(summary.p50),
            millis(summary.p99),
            summary.late_frames,
            summary.dropped_frames,
        );
    }

    fn schedule_next(&mut self, event_loop: &ActiveEventLoop, now: Instant) {
        if matches!(
            self.args.present_mode,
            wgpu::PresentMode::Fifo | wgpu::PresentMode::FifoRelaxed
        ) {
            // Fifo's present call is the pacer; ask for the next frame at once.
            self.next_deadline = None;
            event_loop.set_control_flow(ControlFlow::Wait);
            if let Some(window) = &self.window {
                window.request_redraw();
            }
            return;
        }

        let interval = Duration::from_secs_f64(1.0 / self.refresh_hz);
        let started = self.started.unwrap_or(now);
        let target =
            started + Duration::from_secs_f64(self.presented_frames as f64 / self.refresh_hz);
        let deadline = if target > now { target } else { now + interval };
        self.next_deadline = Some(deadline);
        event_loop.set_control_flow(ControlFlow::WaitUntil(deadline));
    }

    fn print_summary(&self) {
        let summary = schedule::summarize(&self.intervals, self.refresh_hz);
        let acquires = schedule::duration_stats(&self.acquires);
        let presents = schedule::duration_stats(&self.presents);
        let wall = self
            .last_present
            .zip(self.started)
            .map(|(last, start)| last.duration_since(start))
            .unwrap_or_default();

        println!();
        println!("--- nova-render probe summary ---");
        if let Some(info) = &self.info {
            println!(
                "adapter: {} ({}, driver {})",
                info.adapter, info.backend, info.driver
            );
            println!(
                "surface: {}x{} {:?}, present {}",
                info.surface_size.width,
                info.surface_size.height,
                info.format,
                present_mode_name(info.present_mode)
            );
            println!(
                "available present modes: {:?}",
                info.available_present_modes
                    .iter()
                    .map(|mode| present_mode_name(*mode))
                    .collect::<Vec<_>>()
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
                "display refresh: {:.3} Hz (monitor did not report a rate; fallback)",
                self.refresh_hz
            ),
        }
        println!("source: {SOURCE_FPS:.3} fps, blend from wall clock");
        println!(
            "duration: {:.3} s, presented frames: {}",
            wall.as_secs_f64(),
            self.presented_frames
        );
        println!("achieved: {:.2} fps", summary.achieved_fps);
        println!("interval p50: {:.3} ms", millis(summary.p50));
        println!("interval p99: {:.3} ms", millis(summary.p99));
        println!("interval max: {:.3} ms", millis(summary.max));
        println!(
            "late (>1.5x {:0.3} ms): {}",
            millis(summary.expected),
            summary.late_frames
        );
        println!("dropped (missed refresh slots): {}", summary.dropped_frames);
        println!(
            "acquire p50/p99: {:.3} / {:.3} ms",
            millis(acquires.p50),
            millis(acquires.p99)
        );
        println!(
            "submit+present p50/p99: {:.3} / {:.3} ms",
            millis(presents.p50),
            millis(presents.p99)
        );
    }
}

impl ApplicationHandler for Probe {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }

        let attributes = Window::default_attributes()
            .with_title("Nova render probe")
            .with_inner_size(PhysicalSize::new(WINDOW_WIDTH, WINDOW_HEIGHT));
        let window = match event_loop.create_window(attributes) {
            Ok(window) => Arc::new(window),
            Err(error) => {
                eprintln!("could not create window: {error}");
                event_loop.exit();
                return;
            }
        };

        let renderer = match Renderer::new(window.clone(), self.args.present_mode) {
            Ok(renderer) => renderer,
            Err(error) => {
                eprintln!("could not initialize renderer: {error}");
                event_loop.exit();
                return;
            }
        };

        let monitor = window.current_monitor();
        self.refresh_millihertz = monitor
            .as_ref()
            .and_then(|monitor| monitor.refresh_rate_millihertz());
        self.refresh_hz = self
            .refresh_millihertz
            .map(|millihertz| millihertz as f64 / 1000.0)
            .filter(|hz| hz.is_finite() && *hz > 0.0)
            .unwrap_or(60.0);
        self.monitor_name = monitor.as_ref().and_then(|monitor| monitor.name());
        self.monitor_size = monitor.as_ref().map(|monitor| monitor.size());
        self.info = Some(renderer.info().clone());
        self.renderer = Some(renderer);
        self.window = Some(window.clone());
        window.focus_window();

        if let Some(info) = &self.info {
            println!("nova-render probe");
            println!(
                "adapter: {} ({}, driver {})",
                info.adapter, info.backend, info.driver
            );
            println!(
                "surface: {}x{} {:?}, present {}",
                info.surface_size.width,
                info.surface_size.height,
                info.format,
                present_mode_name(info.present_mode)
            );
            println!(
                "available present modes: {:?}",
                info.available_present_modes
                    .iter()
                    .map(|mode| present_mode_name(*mode))
                    .collect::<Vec<_>>()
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
        println!(
            "display refresh: {:.3} Hz{}",
            self.refresh_hz,
            self.refresh_millihertz
                .map(|millihertz| format!(" ({millihertz} mHz)"))
                .unwrap_or_else(|| " (fallback)".to_owned())
        );
        println!("source: {SOURCE_FPS:.3} fps, wall-clock blend");
        println!("probe: {:.1} s", self.args.seconds);
        println!();

        event_loop.set_control_flow(ControlFlow::Wait);
        window.request_redraw();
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
        if let Some(renderer) = self.renderer.as_mut() {
            renderer.on_window_event(&window, &event);
        }
        match event {
            WindowEvent::CloseRequested | WindowEvent::Destroyed => event_loop.exit(),
            WindowEvent::Resized(size) => {
                if let Some(renderer) = self.renderer.as_mut() {
                    renderer.resize(size);
                }
            }
            WindowEvent::Occluded(occluded) => {
                if occluded {
                    let deadline = Instant::now() + OCCLUDED_RETRY;
                    self.next_deadline = Some(deadline);
                    event_loop.set_control_flow(ControlFlow::WaitUntil(deadline));
                } else {
                    self.next_deadline = None;
                    event_loop.set_control_flow(ControlFlow::Wait);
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

fn present_mode_name(mode: wgpu::PresentMode) -> &'static str {
    match mode {
        wgpu::PresentMode::AutoVsync => "auto-vsync",
        wgpu::PresentMode::AutoNoVsync => "auto-novsync",
        wgpu::PresentMode::Fifo => "fifo",
        wgpu::PresentMode::FifoRelaxed => "fifo-relaxed",
        wgpu::PresentMode::Immediate => "immediate",
        wgpu::PresentMode::Mailbox => "mailbox",
    }
}

fn millis(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1000.0
}

fn usage() -> &'static str {
    "usage: render_probe [--seconds <f64>] [--present-mode fifo|fifo-relaxed|mailbox|immediate]\n\
     \n\
     Defaults: --seconds 10, --present-mode fifo\n\
     The window is 1920x1080; the probe exits after the requested duration."
}

fn parse_args() -> Result<Args, String> {
    let mut args = Args {
        seconds: 10.0,
        present_mode: wgpu::PresentMode::Fifo,
        help: false,
    };
    let mut input = std::env::args().skip(1);
    while let Some(arg) = input.next() {
        match arg.as_str() {
            "--seconds" => {
                let value = input.next().ok_or("--seconds needs a value")?;
                let seconds: f64 = value
                    .parse()
                    .map_err(|_| format!("invalid --seconds value: {value}"))?;
                if !seconds.is_finite() || seconds <= 0.0 {
                    return Err("--seconds must be a positive finite number".to_owned());
                }
                args.seconds = seconds;
            }
            "--present-mode" => {
                let value = input.next().ok_or("--present-mode needs a value")?;
                args.present_mode = match value.as_str() {
                    "fifo" => wgpu::PresentMode::Fifo,
                    "fifo-relaxed" => wgpu::PresentMode::FifoRelaxed,
                    "mailbox" => wgpu::PresentMode::Mailbox,
                    "immediate" => wgpu::PresentMode::Immediate,
                    other => {
                        return Err(format!(
                            "unknown present mode {other}; use fifo, fifo-relaxed, mailbox or immediate"
                        ))
                    }
                };
            }
            "--help" | "-h" => args.help = true,
            other => return Err(format!("unknown argument: {other}")),
        }
    }
    Ok(args)
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = match parse_args() {
        Ok(args) => args,
        Err(error) => {
            eprintln!("error: {error}\n\n{}", usage());
            std::process::exit(2);
        }
    };
    if args.help {
        println!("{}", usage());
        return Ok(());
    }

    let event_loop = EventLoop::new()?;
    event_loop.set_control_flow(ControlFlow::Wait);
    let mut probe = Probe::new(args);
    event_loop.run_app(&mut probe)?;
    Ok(())
}
