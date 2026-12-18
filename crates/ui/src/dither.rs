//! Offscreen 16-bit float composition with final dithered blit to 8-bit window
//! surfaces. Keeps Rune's built-in backdrop blur, translucent glass tints, and
//! gradients in 16-bit precision until a single interleaved-gradient-noise
//! dither at the 8-bit presentation boundary—eliminating blur banding without
//! patching or vendoring Rune.
use crate::shell::AppState;

const HDR_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba16Float;

const DITHER_WGSL: &str = r#"
@group(0) @binding(0) var src: texture_2d<f32>;

@vertex
fn vs(@builtin(vertex_index) idx: u32) -> @builtin(position) vec4<f32> {
    // Fullscreen triangle covering clip space [-1, 1]^2 with no vertex buffer.
    let x = f32((idx << 1u) & 2u) * 2.0 - 1.0;
    let y = 1.0 - f32(idx & 2u) * 2.0;
    return vec4<f32>(x, y, 0.0, 1.0);
}

// Interleaved gradient noise (Jimenez 2014): uniform in [0, 1) per pixel.
fn ign(p: vec2<f32>) -> f32 {
    return fract(52.9829189 * fract(dot(p, vec2<f32>(0.06711056, 0.00583715))));
}

fn srgb_encode(x: vec3<f32>) -> vec3<f32> {
    let v = clamp(x, vec3<f32>(0.0), vec3<f32>(1.0));
    return select(
        1.055 * pow(v, vec3<f32>(1.0 / 2.4)) - 0.055,
        v * 12.92,
        v <= vec3<f32>(0.0031308),
    );
}

fn srgb_decode(x: vec3<f32>) -> vec3<f32> {
    let v = clamp(x, vec3<f32>(0.0), vec3<f32>(1.0));
    return select(
        pow((v + 0.055) / 1.055, vec3<f32>(2.4)),
        v / 12.92,
        v <= vec3<f32>(0.04045),
    );
}

// When Rune renders with srgb_blend = true, the Rgba16Float intermediate holds
// sRGB-encoded values and the window target is non-sRGB unorm8. Keeping |d|
// strictly below 0.5/255 guarantees pure 0.0 and 1.0 never round to 1 or 254
// under GPU round-to-nearest-even while dithering all sub-LSB levels smoothly.
@fragment
fn fs_srgb(@builtin(position) pos: vec4<f32>) -> @location(0) vec4<f32> {
    let c = textureLoad(src, vec2<i32>(pos.xy), 0);
    let d = (ign(floor(pos.xy)) - 0.5) * (0.99 / 255.0);
    return vec4<f32>(clamp(c.rgb + vec3<f32>(d), vec3<f32>(0.0), vec3<f32>(1.0)), c.a);
}

// When srgb_blend = false, Rgba16Float holds linear values and the *Srgb window
// target applies sRGB encoding on write; dither in sRGB space before encoding.
@fragment
fn fs_linear(@builtin(position) pos: vec4<f32>) -> @location(0) vec4<f32> {
    let c = textureLoad(src, vec2<i32>(pos.xy), 0);
    let d = (ign(floor(pos.xy)) - 0.5) * (0.99 / 255.0);
    let dithered_srgb = clamp(srgb_encode(c.rgb) + vec3<f32>(d), vec3<f32>(0.0), vec3<f32>(1.0));
    return vec4<f32>(srgb_decode(dithered_srgb), c.a);
}
"#;

struct BlitPipelines {
    device: rune::compose::DeviceKey,
    format: wgpu::TextureFormat,
    bind_layout: wgpu::BindGroupLayout,
    srgb: wgpu::RenderPipeline,
    linear: wgpu::RenderPipeline,
}

struct OffscreenTarget {
    device: rune::compose::DeviceKey,
    size: (u32, u32),
    view: wgpu::TextureView,
    bind_group: wgpu::BindGroup,
}

/// Rune [`rune::Compositor`] that eliminates 8-bit banding on blurred glass
/// surfaces by rendering blurred frames into an `Rgba16Float` intermediate and
/// dithering on the final copy to the 8-bit window target. Frames without
/// backdrop blur bypass the offscreen target completely.
#[derive(Default)]
pub(crate) struct DitherCompositor {
    pipelines: Option<BlitPipelines>,
    offscreen: Option<OffscreenTarget>,
}

impl DitherCompositor {
    fn is_8bit_target(format: wgpu::TextureFormat) -> bool {
        matches!(
            format,
            wgpu::TextureFormat::Bgra8Unorm
                | wgpu::TextureFormat::Bgra8UnormSrgb
                | wgpu::TextureFormat::Rgba8Unorm
                | wgpu::TextureFormat::Rgba8UnormSrgb
        )
    }

    fn ensure_pipelines(
        &mut self,
        device_key: rune::compose::DeviceKey,
        device: &wgpu::Device,
        format: wgpu::TextureFormat,
    ) {
        let valid = self
            .pipelines
            .as_ref()
            .is_some_and(|p| p.device == device_key && p.format == format);
        if valid {
            return;
        }
        self.offscreen = None;
        let bind_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("folio dither blit"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Texture {
                    sample_type: wgpu::TextureSampleType::Float { filterable: false },
                    view_dimension: wgpu::TextureViewDimension::D2,
                    multisampled: false,
                },
                count: None,
            }],
        });
        let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("folio dither blit"),
            bind_group_layouts: &[Some(&bind_layout)],
            immediate_size: 0,
        });
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("folio dither blit"),
            source: wgpu::ShaderSource::Wgsl(DITHER_WGSL.into()),
        });
        let make = |entry: &str| {
            device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some("folio dither blit"),
                layout: Some(&layout),
                vertex: wgpu::VertexState {
                    module: &shader,
                    entry_point: Some("vs"),
                    compilation_options: Default::default(),
                    buffers: &[],
                },
                primitive: wgpu::PrimitiveState::default(),
                depth_stencil: None,
                multisample: wgpu::MultisampleState::default(),
                fragment: Some(wgpu::FragmentState {
                    module: &shader,
                    entry_point: Some(entry),
                    compilation_options: Default::default(),
                    targets: &[Some(wgpu::ColorTargetState {
                        format,
                        blend: None,
                        write_mask: wgpu::ColorWrites::ALL,
                    })],
                }),
                multiview_mask: None,
                cache: None,
            })
        };
        self.pipelines = Some(BlitPipelines {
            device: device_key,
            format,
            bind_layout,
            srgb: make("fs_srgb"),
            linear: make("fs_linear"),
        });
    }

    fn ensure_offscreen(
        &mut self,
        device_key: rune::compose::DeviceKey,
        device: &wgpu::Device,
        size: (u32, u32),
    ) {
        let valid = self
            .offscreen
            .as_ref()
            .is_some_and(|t| t.device == device_key && t.size == size);
        if valid {
            return;
        }
        let bind_layout = &self
            .pipelines
            .as_ref()
            .expect("pipelines built before offscreen target")
            .bind_layout;
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("folio hdr backdrop target"),
            size: wgpu::Extent3d {
                width: size.0,
                height: size.1,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: HDR_FORMAT,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                | wgpu::TextureUsages::TEXTURE_BINDING
                | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("folio dither blit"),
            layout: bind_layout,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::TextureView(&view),
            }],
        });
        self.offscreen = Some(OffscreenTarget {
            device: device_key,
            size,
            view,
            bind_group,
        });
    }
}

impl rune::Compositor<AppState> for DitherCompositor {
    fn draws_own(&self) -> bool {
        // Draws only Rune's UI instances, so Rune can keep skipping idle frames.
        false
    }

    fn render(&mut self, f: &mut rune::Frame<'_, AppState>) {
        let has_blur = f
            .rt
            .instances
            .iter()
            .any(|i| i.kind() == Some(rune::render::Kind::BackdropBlur));
        if !has_blur || !Self::is_8bit_target(f.format) || f.size.0 == 0 || f.size.1 == 0 {
            self.offscreen = None;
            f.draw_ui();
            return;
        }
        let device_key = f.device_key();
        self.ensure_pipelines(device_key, f.device, f.format);
        self.ensure_offscreen(device_key, f.device, f.size);

        let clear = f.rt.clear_color();
        f.ui.add_format(f.device, HDR_FORMAT);
        f.ui.set_fade_stops(f.rt.fade_stops());
        f.ui.prepare(
            f.device,
            f.queue,
            &mut f.rt.text.atlas,
            &f.rt.instances,
            f.size,
        );
        f.ui.encode_layers(f.encoder);

        let offscreen = self.offscreen.as_ref().expect("offscreen target");
        let pipelines = self.pipelines.as_ref().expect("dither pipelines");
        let clear_color = wgpu::Color {
            r: clear[0] as f64,
            g: clear[1] as f64,
            b: clear[2] as f64,
            a: clear[3] as f64,
        };
        let count = f.rt.instances.len() as u32;
        f.ui.draw_target_range_with(
            f.encoder,
            &offscreen.view,
            HDR_FORMAT,
            wgpu::LoadOp::Clear(clear_color),
            0..count,
            &mut |_, _| {},
        );

        let srgb_blend = f.srgb_blend();
        let mut pass = f.encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("folio dither present"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: f.target,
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
        pass.set_pipeline(if srgb_blend {
            &pipelines.srgb
        } else {
            &pipelines.linear
        });
        pass.set_bind_group(0, &offscreen.bind_group, &[]);
        pass.draw(0..3, 0..1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ign(x: u32, y: u32) -> f32 {
        let dot = x as f32 * 0.06711056 + y as f32 * 0.00583715;
        (52.9829189 * dot.fract()).fract()
    }

    fn quantize_dithered(value: f32, x: u32, y: u32) -> u8 {
        let d = (ign(x, y) - 0.5) * (0.99 / 255.0);
        let out = (value + d).clamp(0.0, 1.0);
        (out * 255.0 + 0.5).floor().clamp(0.0, 255.0) as u8
    }

    #[::core::prelude::v1::test]
    fn dither_preserves_black_and_white_while_eliminating_sub_lsb_quantization_error() {
        // Pure black and pure white must never speckle across the canvas.
        for y in 0..32 {
            for x in 0..32 {
                assert_eq!(quantize_dithered(0.0, x, y), 0);
                assert_eq!(quantize_dithered(1.0, x, y), 255);
            }
        }
        // A half-step value (120.5 / 255) must average tightly around 120.5
        // instead of collapsing flat to 120 or 121 (banding).
        let mut sum = 0u64;
        let mut lo = 0u32;
        let mut hi = 0u32;
        for y in 0..64 {
            for x in 0..64 {
                let q = quantize_dithered(120.5 / 255.0, x, y);
                assert!(q == 120 || q == 121, "unexpected quantized level {q}");
                sum += q as u64;
                if q == 120 {
                    lo += 1;
                } else {
                    hi += 1;
                }
            }
        }
        let mean = sum as f64 / (64.0 * 64.0);
        assert!((mean - 120.5).abs() < 0.05, "mean={mean}");
        assert!(lo > 1800 && hi > 1800, "lo={lo} hi={hi}");
    }

    #[::core::prelude::v1::test]
    fn eight_bit_target_detection_matches_swapchain_formats() {
        assert!(DitherCompositor::is_8bit_target(
            wgpu::TextureFormat::Bgra8Unorm
        ));
        assert!(DitherCompositor::is_8bit_target(
            wgpu::TextureFormat::Bgra8UnormSrgb
        ));
        assert!(DitherCompositor::is_8bit_target(
            wgpu::TextureFormat::Rgba8Unorm
        ));
        assert!(DitherCompositor::is_8bit_target(
            wgpu::TextureFormat::Rgba8UnormSrgb
        ));
        assert!(!DitherCompositor::is_8bit_target(
            wgpu::TextureFormat::Rgba16Float
        ));
    }

    #[::core::prelude::v1::test]
    fn gpu_dither_shader_compiles_and_dithers_hdr_to_8bit() {
        let instance = wgpu::Instance::default();
        let adapter = pollster_block(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::LowPower,
            compatible_surface: None,
            force_fallback_adapter: false,
            ..Default::default()
        }));
        let Ok(adapter) = adapter else {
            return;
        };
        let Ok((device, queue)) =
            pollster_block(adapter.request_device(&wgpu::DeviceDescriptor::default()))
        else {
            return;
        };
        let mut compositor = DitherCompositor::default();
        let mut renderer = rune::render::Renderer::new(&device, wgpu::TextureFormat::Rgba8Unorm);
        // Verify Rune's Renderer accepts Rgba16Float via `add_format`.
        renderer.add_format(&device, HDR_FORMAT);
        let key = renderer.device_key();
        compositor.ensure_pipelines(key, &device, wgpu::TextureFormat::Rgba8Unorm);
        compositor.ensure_offscreen(key, &device, (64, 64));

        // Clear the 16-bit offscreen target to 120.5 / 255.0 (a half-step that
        // rounds flat without dithering) and blit it through `fs_srgb`.
        let out_tex = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("dither test out"),
            size: wgpu::Extent3d {
                width: 64,
                height: 64,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let out_view = out_tex.create_view(&wgpu::TextureViewDescriptor::default());
        let readback = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("dither test readback"),
            size: 64 * 64 * 4,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });

        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
        {
            let offscreen = compositor.offscreen.as_ref().unwrap();
            let _clear = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("seed hdr"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &offscreen.view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color {
                            r: 120.5 / 255.0,
                            g: 0.0,
                            b: 1.0,
                            a: 1.0,
                        }),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
        }
        {
            let offscreen = compositor.offscreen.as_ref().unwrap();
            let pipelines = compositor.pipelines.as_ref().unwrap();
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("blit dither"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &out_view,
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
            pass.set_pipeline(&pipelines.srgb);
            pass.set_bind_group(0, &offscreen.bind_group, &[]);
            pass.draw(0..3, 0..1);
        }
        encoder.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture: &out_tex,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyBufferInfo {
                buffer: &readback,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(64 * 4),
                    rows_per_image: Some(64),
                },
            },
            wgpu::Extent3d {
                width: 64,
                height: 64,
                depth_or_array_layers: 1,
            },
        );
        queue.submit([encoder.finish()]);
        let slice = readback.slice(..);
        let (tx, rx) = std::sync::mpsc::channel();
        slice.map_async(wgpu::MapMode::Read, move |res| {
            let _ = tx.send(res);
        });
        let _ = device.poll(wgpu::PollType::wait_indefinitely());
        rx.recv().unwrap().unwrap();
        let data = slice.get_mapped_range().unwrap();
        let (mut lo, mut hi) = (0u32, 0u32);
        for px in data.chunks_exact(4) {
            assert!(px[0] == 120 || px[0] == 121, "r={}", px[0]);
            if px[0] == 120 {
                lo += 1;
            } else {
                hi += 1;
            }
            assert_eq!(px[1], 0, "pure black channel must not speckle");
            assert_eq!(px[2], 255, "pure white channel must not speckle");
            assert_eq!(px[3], 255, "alpha preserved");
        }
        // Unlike the CPU model, real GPUs split near, not at, 50/50 (RADV gives
        // about 56/44): the 16-bit intermediate and the hardware's float-to-unorm
        // rounding move the threshold. Without dithering one side would be empty.
        assert!(
            lo > 1400 && hi > 1400,
            "expected a near-even dither split, got lo={lo} hi={hi}"
        );
        drop(data);
        readback.unmap();
    }

    fn pollster_block<F: std::future::Future>(f: F) -> F::Output {
        let mut f = std::pin::pin!(f);
        let waker = std::task::Waker::noop();
        let mut cx = std::task::Context::from_waker(waker);
        loop {
            match f.as_mut().poll(&mut cx) {
                std::task::Poll::Ready(out) => return out,
                std::task::Poll::Pending => std::thread::yield_now(),
            }
        }
    }
}
