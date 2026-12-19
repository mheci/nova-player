#![forbid(unsafe_code)]
//! Headless phase timings for the same WGSL as `nova-render`.
//!
//! Measures CPU-side cost of YUV plane uploads (queue.write_texture), command
//! encoding/submit, and submit-to-completion (a device poll, so it includes GPU
//! execution). No window, no surface, no display-mode change, no admin.
//! Present/acquire timings come from the target's own probe stdout instead.

use std::sync::mpsc;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, PartialEq)]
struct Args {
    seconds: f64,
    width: u32,
    height: u32,
    hz: f64,
    layers: u32,
    readback: bool,
    help: bool,
}

fn usage() -> &'static str {
    "usage: gpu-phase-probe [--seconds N] [--width N] [--height N] [--hz N] [--layers 1|2] [--readback]\n\
     \n\
     Defaults: --seconds 10 --width 1920 --height 1080 --hz 180 --layers 1\n\
     The shader is crates/nova-render/src/video.wgsl; target is offscreen Rgba8Unorm.\n\
     Timings are CPU call durations; completion includes GPU execution via device.poll."
}

fn parse_args_from<I, S>(iter: I) -> Result<Args, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut args = Args {
        seconds: 10.0,
        width: 1920,
        height: 1080,
        hz: 180.0,
        layers: 1,
        readback: false,
        help: false,
    };
    let mut input = iter.into_iter();
    while let Some(raw) = input.next() {
        let arg = raw.as_ref();
        match arg {
            "--seconds" | "--width" | "--height" | "--hz" | "--layers" => {
                let val_raw = input.next().ok_or_else(|| format!("{arg} needs a value"))?;
                let value = val_raw.as_ref();
                match arg {
                    "--seconds" => args.seconds = value.parse().map_err(|_| "bad --seconds")?,
                    "--width" => args.width = value.parse().map_err(|_| "bad --width")?,
                    "--height" => args.height = value.parse().map_err(|_| "bad --height")?,
                    "--hz" => args.hz = value.parse().map_err(|_| "bad --hz")?,
                    "--layers" => args.layers = value.parse().map_err(|_| "bad --layers")?,
                    _ => unreachable!(),
                }
            }
            "--readback" => args.readback = true,
            "--help" | "-h" => args.help = true,
            other => return Err(format!("unknown argument: {other}")),
        }
    }
    if args.help {
        return Ok(args);
    }
    if !(args.seconds > 0.0 && args.seconds.is_finite())
        || !(args.hz > 0.0 && args.hz.is_finite())
        || args.width == 0
        || args.height == 0
        || !(1..=2).contains(&args.layers)
    {
        return Err("invalid arguments".into());
    }
    Ok(args)
}

fn parse_args() -> Result<Args, String> {
    parse_args_from(std::env::args().skip(1))
}

fn plane(device: &wgpu::Device, label: &'static str, w: u32, h: u32, layers: u32) -> wgpu::Texture {
    device.create_texture(&wgpu::TextureDescriptor {
        label: Some(label),
        size: wgpu::Extent3d {
            width: w,
            height: h,
            depth_or_array_layers: layers,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::R8Unorm,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    })
}

fn array_view(texture: &wgpu::Texture) -> wgpu::TextureView {
    texture.create_view(&wgpu::TextureViewDescriptor {
        dimension: Some(wgpu::TextureViewDimension::D2Array),
        ..Default::default()
    })
}

fn texture_entry(binding: u32) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::FRAGMENT,
        ty: wgpu::BindingType::Texture {
            sample_type: wgpu::TextureSampleType::Float { filterable: true },
            view_dimension: wgpu::TextureViewDimension::D2Array,
            multisampled: false,
        },
        count: None,
    }
}

struct Stats {
    p50: f64,
    p99: f64,
    max: f64,
}

fn stats(values: &[Duration]) -> Stats {
    if values.is_empty() {
        return Stats {
            p50: 0.0,
            p99: 0.0,
            max: 0.0,
        };
    }
    let mut sorted: Vec<f64> = values
        .iter()
        .map(|value| value.as_secs_f64() * 1000.0)
        .collect();
    sorted.sort_by(f64::total_cmp);
    let rank = |p: f64| {
        let idx = ((p * sorted.len() as f64).ceil() as usize).saturating_sub(1);
        sorted[idx.min(sorted.len() - 1)]
    };
    Stats {
        p50: rank(0.50),
        p99: rank(0.99),
        max: *sorted.last().expect("non-empty"),
    }
}

fn line(key: &str, value: &str) {
    println!("{key:<28} {value}");
}

fn ms(value: f64) -> String {
    format!("{value:.3} ms")
}

fn wait_for_gpu(device: &wgpu::Device, timeout: Duration) -> Result<(), String> {
    match device.poll(wgpu::PollType::Wait {
        submission_index: None,
        timeout: Some(timeout),
    }) {
        Ok(_) => Ok(()),
        Err(error) => Err(format!("GPU device poll failed: {error}")),
    }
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

    let instance = wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle());
    let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
        power_preference: wgpu::PowerPreference::HighPerformance,
        ..Default::default()
    }))
    .map_err(|_| "no GPU adapter")?;
    let adapter_name = adapter.get_info().name;
    let (device, queue) =
        pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor::default()))?;

    let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("phase-layout"),
        entries: &[
            texture_entry(0),
            texture_entry(1),
            texture_entry(2),
            wgpu::BindGroupLayoutEntry {
                binding: 3,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                count: None,
            },
            wgpu::BindGroupLayoutEntry {
                binding: 4,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            },
        ],
    });
    let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
        mag_filter: wgpu::FilterMode::Linear,
        min_filter: wgpu::FilterMode::Linear,
        ..Default::default()
    });
    let uniform = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("phase-uniform"),
        size: 16,
        usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    queue.write_buffer(&uniform, 0, &[0u8; 16]);

    // Append a valid single-layer entry point when `--layers 1` is selected so
    // the fragment pass does not index out-of-bounds array layer 1.
    let base_wgsl = include_str!("../../../../crates/nova-render/src/video.wgsl");
    let wgsl_source = format!(
        "{base_wgsl}\n\
         @fragment\n\
         fn fs_main_single(input: VsOut) -> @location(0) vec4<f32> {{\n\
             let weight = clamp(blend.x, 0.0, 0.0);\n\
             let rgb = mix(sample_frame(0, input.uv), sample_frame(0, input.uv), weight);\n\
             return vec4<f32>(rgb, 1.0);\n\
         }}\n"
    );
    let fragment_entry = if args.layers == 1 {
        "fs_main_single"
    } else {
        "fs_main"
    };

    let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("phase-shader"),
        source: wgpu::ShaderSource::Wgsl(wgsl_source.into()),
    });
    let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some("phase-pipeline-layout"),
        bind_group_layouts: &[Some(&layout)],
        immediate_size: 0,
    });
    let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("phase-pipeline"),
        layout: Some(&pipeline_layout),
        vertex: wgpu::VertexState {
            module: &shader,
            entry_point: Some("vs_main"),
            compilation_options: Default::default(),
            buffers: &[],
        },
        fragment: Some(wgpu::FragmentState {
            module: &shader,
            entry_point: Some(fragment_entry),
            compilation_options: Default::default(),
            targets: &[Some(wgpu::ColorTargetState {
                format: wgpu::TextureFormat::Rgba8Unorm,
                blend: None,
                write_mask: wgpu::ColorWrites::ALL,
            })],
        }),
        primitive: wgpu::PrimitiveState::default(),
        depth_stencil: None,
        multisample: wgpu::MultisampleState::default(),
        multiview_mask: None,
        cache: None,
    });

    let cw = args.width.div_ceil(2);
    let ch = args.height.div_ceil(2);
    let planes = [
        plane(&device, "phase-y", args.width, args.height, args.layers),
        plane(&device, "phase-u", cw, ch, args.layers),
        plane(&device, "phase-v", cw, ch, args.layers),
    ];
    let views: Vec<_> = planes.iter().map(array_view).collect();
    let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("phase-bind-group"),
        layout: &layout,
        entries: &[
            wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::TextureView(&views[0]),
            },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: wgpu::BindingResource::TextureView(&views[1]),
            },
            wgpu::BindGroupEntry {
                binding: 2,
                resource: wgpu::BindingResource::TextureView(&views[2]),
            },
            wgpu::BindGroupEntry {
                binding: 3,
                resource: wgpu::BindingResource::Sampler(&sampler),
            },
            wgpu::BindGroupEntry {
                binding: 4,
                resource: uniform.as_entire_binding(),
            },
        ],
    });
    let target = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("phase-target"),
        size: wgpu::Extent3d {
            width: args.width,
            height: args.height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    let target_view = target.create_view(&wgpu::TextureViewDescriptor::default());
    let row_bytes = args.width * 4;
    let padded_bytes = row_bytes.div_ceil(256) * 256;
    let readback = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("phase-readback"),
        size: u64::from(padded_bytes) * u64::from(args.height),
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });

    let y_data = vec![100u8; (args.width * args.height * args.layers) as usize];
    let uv_data = vec![128u8; (cw * ch * args.layers) as usize];
    let plane_specs: [(u32, u32, &[u8], &wgpu::Texture); 3] = [
        (args.width, args.height, &y_data, &planes[0]),
        (cw, ch, &uv_data, &planes[1]),
        (cw, ch, &uv_data, &planes[2]),
    ];

    let mut uploads = Vec::new();
    let mut encodes = Vec::new();
    let mut submits = Vec::new();
    let mut completions = Vec::new();
    let mut readbacks = Vec::new();
    let mut intervals = Vec::new();
    let period = Duration::from_secs_f64(1.0 / args.hz);
    let started = Instant::now();
    let mut frame: u64 = 0;
    let mut last = None;

    while started.elapsed().as_secs_f64() < args.seconds {
        let target_time = started + period.mul_f64(frame as f64);
        if let Some(wait) = target_time.checked_duration_since(Instant::now()) {
            std::thread::sleep(wait);
        }
        frame += 1;

        let upload_start = Instant::now();
        for &(width, height, data, texture) in &plane_specs {
            let plane_len = (width * height) as usize;
            for layer in 0..args.layers {
                queue.write_texture(
                    wgpu::TexelCopyTextureInfo {
                        texture,
                        mip_level: 0,
                        origin: wgpu::Origin3d {
                            x: 0,
                            y: 0,
                            z: layer,
                        },
                        aspect: wgpu::TextureAspect::All,
                    },
                    &data[plane_len * layer as usize..plane_len * (layer as usize + 1)],
                    wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(width),
                        rows_per_image: Some(height),
                    },
                    wgpu::Extent3d {
                        width,
                        height,
                        depth_or_array_layers: 1,
                    },
                );
            }
        }
        uploads.push(upload_start.elapsed());

        let encode_start = Instant::now();
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("phase-frame"),
        });
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("phase-pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &target_view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            pass.set_pipeline(&pipeline);
            pass.set_bind_group(0, &bind_group, &[]);
            pass.draw(0..3, 0..1);
        }
        if args.readback {
            encoder.copy_texture_to_buffer(
                wgpu::TexelCopyTextureInfo {
                    texture: &target,
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                wgpu::TexelCopyBufferInfo {
                    buffer: &readback,
                    layout: wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(padded_bytes),
                        rows_per_image: Some(args.height),
                    },
                },
                wgpu::Extent3d {
                    width: args.width,
                    height: args.height,
                    depth_or_array_layers: 1,
                },
            );
        }
        let commands = encoder.finish();
        encodes.push(encode_start.elapsed());

        let submit_start = Instant::now();
        queue.submit(Some(commands));
        submits.push(submit_start.elapsed());

        let completion_start = Instant::now();
        wait_for_gpu(&device, Duration::from_secs(30))?;
        completions.push(completion_start.elapsed());

        if args.readback {
            let readback_start = Instant::now();
            let (tx, rx) = mpsc::channel();
            readback.map_async(wgpu::MapMode::Read, .., move |result| {
                let _ = tx.send(result);
            });
            let map_deadline = Instant::now() + Duration::from_secs(30);
            loop {
                match rx.try_recv() {
                    Ok(Ok(())) => break,
                    Ok(Err(error)) => {
                        return Err(format!("readback buffer map_async failed: {error}").into());
                    }
                    Err(mpsc::TryRecvError::Disconnected) => {
                        return Err("readback map_async channel disconnected".into());
                    }
                    Err(mpsc::TryRecvError::Empty) => {
                        if Instant::now() >= map_deadline {
                            readback.unmap();
                            return Err("readback map_async timed out after 30s".into());
                        }
                        wait_for_gpu(&device, Duration::from_millis(250))?;
                    }
                }
            }
            {
                let view = readback.get_mapped_range(..).map_err(|error| {
                    format!("failed to read mapped range from readback buffer: {error}")
                })?;
                for row in 0..args.height as usize {
                    let start = row * padded_bytes as usize;
                    let _ = &view[start..start + row_bytes as usize];
                }
            }
            readback.unmap();
            readbacks.push(readback_start.elapsed());
        }

        let now = Instant::now();
        if let Some(previous) = last {
            intervals.push(now.duration_since(previous));
        }
        last = Some(now);
    }

    let (upload, encode, submit, completion, interval) = (
        stats(&uploads),
        stats(&encodes),
        stats(&submits),
        stats(&completions),
        stats(&intervals),
    );
    println!();
    println!("--- gpu-phase-probe summary ---");
    line("adapter", &adapter_name);
    line(
        "target",
        &format!(
            "{}x{} Rgba8Unorm, yuv layers {}",
            args.width, args.height, args.layers
        ),
    );
    line("frames", &frame.to_string());
    line(
        "upload p50/p99/max",
        &format!(
            "{} / {} / {}",
            ms(upload.p50),
            ms(upload.p99),
            ms(upload.max)
        ),
    );
    line(
        "encode p50/p99/max",
        &format!(
            "{} / {} / {}",
            ms(encode.p50),
            ms(encode.p99),
            ms(encode.max)
        ),
    );
    line(
        "submit p50/p99/max",
        &format!(
            "{} / {} / {}",
            ms(submit.p50),
            ms(submit.p99),
            ms(submit.max)
        ),
    );
    line(
        "submit->done p50/p99/max",
        &format!(
            "{} / {} / {}",
            ms(completion.p50),
            ms(completion.p99),
            ms(completion.max)
        ),
    );
    if args.readback {
        let read = stats(&readbacks);
        line(
            "readback p50/p99/max",
            &format!("{} / {} / {}", ms(read.p50), ms(read.p99), ms(read.max)),
        );
    }
    line(
        "interval p50/p99/max",
        &format!(
            "{} / {} / {}",
            ms(interval.p50),
            ms(interval.p99),
            ms(interval.max)
        ),
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mute_env() {
        std::env::set_var("NOVA_MUTE", "1");
    }

    #[test]
    fn parse_args_defaults_and_custom_flags() {
        mute_env();
        let defaults = parse_args_from(std::iter::empty::<&str>()).expect("defaults");
        assert_eq!(defaults.seconds, 10.0);
        assert_eq!(defaults.width, 1920);
        assert_eq!(defaults.height, 1080);
        assert_eq!(defaults.hz, 180.0);
        assert_eq!(defaults.layers, 1);
        assert!(!defaults.readback);
        assert!(!defaults.help);

        let custom = parse_args_from([
            "--seconds",
            "2.5",
            "--width",
            "1280",
            "--height",
            "720",
            "--hz",
            "60",
            "--layers",
            "2",
            "--readback",
        ])
        .expect("custom");
        assert_eq!(custom.seconds, 2.5);
        assert_eq!(custom.width, 1280);
        assert_eq!(custom.height, 720);
        assert_eq!(custom.hz, 60.0);
        assert_eq!(custom.layers, 2);
        assert!(custom.readback);
    }

    #[test]
    fn parse_args_help_bypasses_validation_and_rejects_bad_inputs() {
        mute_env();
        let help = parse_args_from(["--layers", "0", "--help"]).expect("help");
        assert!(help.help);

        assert!(parse_args_from(["--layers", "0"]).is_err());
        assert!(parse_args_from(["--layers", "3"]).is_err());
        assert!(parse_args_from(["--seconds", "0"]).is_err());
        assert!(parse_args_from(["--seconds", "-1"]).is_err());
        assert!(parse_args_from(["--seconds", "NaN"]).is_err());
        assert!(parse_args_from(["--width", "0"]).is_err());
        assert!(parse_args_from(["--height", "0"]).is_err());
        assert!(parse_args_from(["--hz", "inf"]).is_err());
        assert!(parse_args_from(["--seconds"]).is_err());
        assert!(parse_args_from(["--bogus"]).is_err());
    }

    #[test]
    fn stats_handles_empty_and_nearest_rank_percentiles() {
        mute_env();
        let empty = stats(&[]);
        assert_eq!((empty.p50, empty.p99, empty.max), (0.0, 0.0, 0.0));

        let samples: Vec<Duration> = (1..=100).map(Duration::from_millis).collect();
        let computed = stats(&samples);
        assert!((computed.p50 - 50.0).abs() < 1e-6);
        assert!((computed.p99 - 99.0).abs() < 1e-6);
        assert!((computed.max - 100.0).abs() < 1e-6);
    }
}
