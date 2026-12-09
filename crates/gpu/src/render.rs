//! The render thread: waits for a change, takes the next drawable, draws
//! every placed pane from its grid in one pass (one instanced draw per pane,
//! clipped to it), presents, then reports the frames it showed.

use crate::grid::{A_HIDDEN, A_SELECTED, A_STRIKE, A_UNDERLINE, DEFAULT_BG};
use crate::mac::Target;
use crate::{Shared, State, Style};
use ab_glyph::{Font, FontVec, PxScale, point};
use std::collections::HashMap;
use std::sync::Arc;

/// Atlas slots per row and rows of slots.
const ACOLS: u32 = 64;
const AROWS: u32 = 64;
/// The glyph index of a solid fill.
const SOLID: u32 = 0xffff;
const WIDE: u32 = 1 << 30;
const MAX_INSTANCES: u64 = 400_000;

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct Inst {
    pos: [f32; 2],
    size: [f32; 2],
    glyph: u32,
    color: u32,
}

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct Uni {
    screen: [f32; 2],
    slot: [f32; 2],
    atlas: [f32; 2],
    cols: f32,
    _p: f32,
}

fn rgba(c: [u8; 4]) -> u32 {
    u32::from_le_bytes(c)
}

/// A frame colour (0xRRGGBB), opaque.
fn rgb(v: u32) -> u32 {
    rgba([(v >> 16) as u8, (v >> 8) as u8, v as u8, 255])
}

/// Faces to fall back on for what the bundled face lacks, loaded on first
/// need: CJK, symbols, then the widest coverage macOS ships.
const FALLBACKS: &[&str] = &[
    "/System/Library/Fonts/Menlo.ttc",
    "/System/Library/Fonts/Hiragino Sans GB.ttc",
    "/System/Library/Fonts/Apple Symbols.ttf",
    "/System/Library/Fonts/Supplemental/Arial Unicode.ttf",
];

/// The faces in use. ab_glyph reads a glyph's outline only when it is
/// drawn, so a large fallback costs about its file size, not a parse of
/// every glyph (fontdue's eager load took ~700 MB for these four).
struct Fonts {
    main: FontVec,
    /// One entry per FALLBACKS face: None until first needed, then the
    /// face, or None inside when it failed to load.
    fallback: Vec<Option<Option<FontVec>>>,
}

impl Fonts {
    fn new(bytes: &[u8]) -> Result<Fonts, String> {
        let main = FontVec::try_from_vec(bytes.to_vec()).map_err(|e| format!("font: {e}"))?;
        Ok(Fonts {
            main,
            fallback: FALLBACKS.iter().map(|_| None).collect(),
        })
    }

    /// The face that has c, else the main face (which draws its notdef).
    /// Fallback faces load one at a time, only when the ones before them
    /// lack c.
    fn for_char(&mut self, c: char) -> &FontVec {
        if self.main.glyph_id(c).0 != 0 {
            return &self.main;
        }
        let mut found = None;
        for (i, path) in FALLBACKS.iter().enumerate() {
            let face = self.fallback[i].get_or_insert_with(|| {
                std::fs::read(path)
                    .ok()
                    .and_then(|b| FontVec::try_from_vec_and_index(b, 0).ok())
            });
            if face.as_ref().is_some_and(|f| f.glyph_id(c).0 != 0) {
                found = Some(i);
                break;
            }
        }
        match found {
            Some(i) => self.fallback[i]
                .as_ref()
                .and_then(|f| f.as_ref())
                .unwrap_or(&self.main),
            None => &self.main,
        }
    }
}

/// The glyph atlas: one slot per (char, wide), drawn the first time it is
/// needed. Slots are the cell's size in device pixels.
struct Atlas {
    tex: wgpu::Texture,
    view: wgpu::TextureView,
    slot: (u32, u32),
    px: f32,
    base: f32,
    map: HashMap<(char, bool), u32>,
    next: u32,
    generation: u64,
}

impl Atlas {
    fn new(device: &wgpu::Device, st: &Style, generation: u64) -> Atlas {
        let slot = (
            (st.cw * st.dpr).ceil().max(1.0) as u32,
            (st.ch * st.dpr).ceil().max(1.0) as u32,
        );
        let tex = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("rsz-gpu glyphs"),
            size: wgpu::Extent3d {
                width: ACOLS * slot.0,
                height: AROWS * slot.1,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::R8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        let view = tex.create_view(&Default::default());
        Atlas {
            tex,
            view,
            slot,
            px: st.px * st.dpr,
            base: (st.base * st.dpr).round(),
            map: HashMap::new(),
            next: 0,
            generation,
        }
    }

    fn full(&self) -> bool {
        self.next + 2 >= ACOLS * AROWS
    }

    /// c's slot, drawn into the atlas the first time. None when it is full.
    fn get(&mut self, c: char, wide: bool, fonts: &mut Fonts, queue: &wgpu::Queue) -> Option<u32> {
        if let Some(s) = self.map.get(&(c, wide)) {
            return Some(*s);
        }
        if wide && self.next % ACOLS == ACOLS - 1 {
            self.next += 1;
        }
        if self.full() {
            return None;
        }
        let slot = self.next;
        self.next += if wide { 2 } else { 1 };
        let (sw, sh) = self.slot;
        let w = sw * if wide { 2 } else { 1 };
        let font = fonts.for_char(c);
        let mut out = vec![0u8; (w * sh) as usize];
        // px is the em size; ab_glyph scales by ascent - descent.
        let em = font.units_per_em().unwrap_or(1000.0);
        let scale = PxScale::from(self.px * font.height_unscaled() / em);
        let glyph = font
            .glyph_id(c)
            .with_scale_and_position(scale, point(0.0, 0.0));
        if let Some(g) = font.outline_glyph(glyph) {
            let b = g.px_bounds();
            // Baseline at the page's; a wide glyph from a fallback face is
            // centred in its two cells.
            let top = self.base as i32 + b.min.y.floor() as i32;
            let left = if wide {
                ((w as f32 - b.width()) / 2.0).max(0.0) as i32
            } else {
                (b.min.x.floor() as i32).max(0)
            };
            g.draw(|x, y, v| {
                let (cx, cy) = (x as i32 + left, y as i32 + top);
                if cx < 0 || cy < 0 || cx >= w as i32 || cy >= sh as i32 {
                    return;
                }
                out[(cy as u32 * w + cx as u32) as usize] = (v.clamp(0.0, 1.0) * 255.0) as u8;
            });
        }
        queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &self.tex,
                mip_level: 0,
                origin: wgpu::Origin3d {
                    x: (slot % ACOLS) * sw,
                    y: (slot / ACOLS) * sh,
                    z: 0,
                },
                aspect: wgpu::TextureAspect::All,
            },
            &out,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(w),
                rows_per_image: Some(sh),
            },
            wgpu::Extent3d {
                width: w,
                height: sh,
                depth_or_array_layers: 1,
            },
        );
        self.map.insert((c, wide), slot);
        Some(slot)
    }
}

/// One pane's share of the instances, and its clip in device pixels.
struct Span {
    clip: (u32, u32, u32, u32),
    range: std::ops::Range<u32>,
}

/// Build every placed pane's instances. False when the atlas filled up
/// part way (the caller starts a fresh atlas and builds again).
fn build(
    st: &State,
    s: &Style,
    atlas: &mut Atlas,
    fonts: &mut Fonts,
    queue: &wgpu::Queue,
    out: &mut Vec<Inst>,
    spans: &mut Vec<Span>,
) -> bool {
    out.clear();
    spans.clear();
    let d = s.dpr;
    let (sw, sh) = (st.size.0 as f32, st.size.1 as f32);
    let top = st.top;
    let (cw, ch) = (s.cw * d, s.ch * d);
    let (slot_w, slot_h) = (atlas.slot.0 as f32, atlas.slot.1 as f32);
    let line = d.round().max(1.0);
    let void = rgba(s.void);
    let selection = rgba(s.selection);
    let mut ids: Vec<&u32> = st.panes.keys().collect();
    ids.sort();
    for id in ids {
        let p = &st.panes[id];
        let Some(pl) = p.place else { continue };
        let [fx, fy, fw, fh] = pl.fill;
        let (x0, y0) = ((fx * d).round(), (fy * d + top).round());
        let (x1, y1) = (
            ((fx + fw) * d).round().min(sw),
            ((fy + fh) * d + top).round().min(sh),
        );
        if x1 <= x0.max(0.0) || y1 <= y0.max(0.0) {
            continue;
        }
        let clip = (
            x0.max(0.0) as u32,
            y0.max(0.0) as u32,
            (x1 - x0.max(0.0)) as u32,
            (y1 - y0.max(0.0)) as u32,
        );
        let start = out.len() as u32;
        out.push(Inst {
            pos: [x0, y0],
            size: [x1 - x0, y1 - y0],
            glyph: SOLID,
            color: void,
        });
        let (ox, oy) = ((pl.cells[0] * d).round(), (pl.cells[1] * d + top).round());
        let g = &p.grid;
        for y in 0..g.rows {
            let ty = oy + y as f32 * ch;
            if ty >= y1 || ty + ch <= y0 {
                continue;
            }
            let row = g.row(y);
            // Backgrounds and the selection, as runs.
            let mut x = 0usize;
            while x < row.len() {
                let c = row[x];
                let mut e = x + 1;
                while e < row.len()
                    && row[e].bg == c.bg
                    && (row[e].attrs & A_SELECTED) == (c.attrs & A_SELECTED)
                {
                    e += 1;
                }
                let (rx, rw) = (ox + x as f32 * cw, (e - x) as f32 * cw);
                if c.bg != DEFAULT_BG {
                    out.push(Inst {
                        pos: [rx, ty],
                        size: [rw, ch],
                        glyph: SOLID,
                        color: rgb(c.bg),
                    });
                }
                if c.attrs & A_SELECTED != 0 {
                    out.push(Inst {
                        pos: [rx, ty],
                        size: [rw, ch],
                        glyph: SOLID,
                        color: selection,
                    });
                }
                x = e;
            }
            // Glyphs, then underlines and strikes.
            for (x, c) in row.iter().enumerate() {
                if c.attrs & A_HIDDEN != 0 || c.cp == 0 || c.cp == b' ' as u32 {
                    continue;
                }
                // A cluster draws its base codepoint for now (the cell has it).
                let ch_ = char::from_u32(c.cp).unwrap_or('\u{fffd}');
                let wide = row.get(x + 1).is_some_and(|n| n.cp == 0)
                    || g.cluster(x as u16, y).is_some_and(|(w, _)| w == 2);
                let Some(slot) = atlas.get(ch_, wide, fonts, queue) else {
                    return false;
                };
                let span = if wide { 2.0 } else { 1.0 };
                out.push(Inst {
                    pos: [ox + x as f32 * cw, ty],
                    size: [slot_w * span, slot_h],
                    glyph: slot | if wide { WIDE } else { 0 },
                    color: rgb(c.fg),
                });
            }
            for (x, c) in row.iter().enumerate() {
                if c.attrs & A_HIDDEN != 0 || c.attrs & (A_UNDERLINE | A_STRIKE) == 0 {
                    continue;
                }
                let ly = if c.attrs & A_UNDERLINE != 0 {
                    ty + ch - 2.0 * d
                } else {
                    ty + (ch / 2.0).floor()
                };
                out.push(Inst {
                    pos: [ox + x as f32 * cw, ly],
                    size: [cw, line],
                    glyph: SOLID,
                    color: rgb(c.fg),
                });
            }
            if out.len() as u64 >= MAX_INSTANCES {
                break;
            }
        }
        out.truncate(MAX_INSTANCES as usize);
        spans.push(Span {
            clip,
            range: start..out.len() as u32,
        });
    }
    true
}

pub(crate) fn spawn(sh: Arc<Shared>, target: Target, font: Vec<u8>) -> Result<(), String> {
    use raw_window_handle::*;
    let instance = wgpu::Instance::new(&wgpu::InstanceDescriptor {
        backends: wgpu::Backends::METAL,
        ..Default::default()
    });
    let target = wgpu::SurfaceTargetUnsafe::RawHandle {
        raw_display_handle: RawDisplayHandle::AppKit(AppKitDisplayHandle::new()),
        raw_window_handle: RawWindowHandle::AppKit(AppKitWindowHandle::new(target.0)),
    };
    let surface = unsafe { instance.create_surface_unsafe(target) }.map_err(|e| e.to_string())?;
    let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
        power_preference: wgpu::PowerPreference::LowPower,
        compatible_surface: Some(&surface),
        force_fallback_adapter: false,
    }))
    .map_err(|e| e.to_string())?;
    let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
        label: Some("rsz-gpu"),
        ..Default::default()
    }))
    .map_err(|e| e.to_string())?;
    let caps = surface.get_capabilities(&adapter);
    // Not sRGB: colours blend as the canvas's do.
    let format = caps
        .formats
        .iter()
        .copied()
        .find(|f| !f.is_srgb())
        .unwrap_or(caps.formats[0]);
    let fonts = Fonts::new(&font)?;
    std::thread::Builder::new()
        .name("rsz-gpu".into())
        .spawn(move || {
            // The painter is what you look at while you type: at the default
            // priority macOS lets it stall for 100-300 ms while the app is in
            // the background, so it runs as user-interactive.
            unsafe extern "C" {
                fn pthread_set_qos_class_self_np(qos: u32, rel: i32) -> i32;
            }
            unsafe { pthread_set_qos_class_self_np(0x21, 0) };
            let fail = Arc::clone(&sh);
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                run(sh, surface, device, queue, format, fonts)
            }));
            // Should the thread die, no pane may be left waiting on an ack,
            // and the app must hear of it.
            if let Err(p) = r {
                let msg = p
                    .downcast_ref::<&str>()
                    .map(|s| s.to_string())
                    .or_else(|| p.downcast_ref::<String>().cloned())
                    .unwrap_or_else(|| "unknown".into());
                fail.fail(format!("the render thread panicked: {msg}"));
            }
        })
        .map_err(|e| e.to_string())?;
    Ok(())
}

fn run(
    sh: Arc<Shared>,
    surface: wgpu::Surface<'static>,
    device: wgpu::Device,
    queue: wgpu::Queue,
    format: wgpu::TextureFormat,
    mut fonts: Fonts,
) {
    let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("rsz-gpu"),
        source: wgpu::ShaderSource::Wgsl(include_str!("shader.wgsl").into()),
    });
    let ubuf = device.create_buffer(&wgpu::BufferDescriptor {
        label: None,
        size: std::mem::size_of::<Uni>() as u64,
        usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    let ibuf = device.create_buffer(&wgpu::BufferDescriptor {
        label: None,
        size: MAX_INSTANCES * std::mem::size_of::<Inst>() as u64,
        usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
        mag_filter: wgpu::FilterMode::Nearest,
        min_filter: wgpu::FilterMode::Nearest,
        ..Default::default()
    });
    let bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: None,
        entries: &[
            wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            },
            wgpu::BindGroupLayoutEntry {
                binding: 1,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Texture {
                    sample_type: wgpu::TextureSampleType::Float { filterable: true },
                    view_dimension: wgpu::TextureViewDimension::D2,
                    multisampled: false,
                },
                count: None,
            },
            wgpu::BindGroupLayoutEntry {
                binding: 2,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                count: None,
            },
        ],
    });
    let pl = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: None,
        bind_group_layouts: &[&bgl],
        push_constant_ranges: &[],
    });
    let pipe = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some("rsz-gpu"),
        layout: Some(&pl),
        vertex: wgpu::VertexState {
            module: &shader,
            entry_point: Some("vs"),
            compilation_options: Default::default(),
            buffers: &[wgpu::VertexBufferLayout {
                array_stride: std::mem::size_of::<Inst>() as u64,
                step_mode: wgpu::VertexStepMode::Instance,
                attributes: &wgpu::vertex_attr_array![0 => Float32x2, 1 => Float32x2, 2 => Uint32, 3 => Uint32],
            }],
        },
        fragment: Some(wgpu::FragmentState {
            module: &shader,
            entry_point: Some("fs"),
            compilation_options: Default::default(),
            targets: &[Some(wgpu::ColorTargetState { format, blend: Some(wgpu::BlendState::ALPHA_BLENDING), write_mask: wgpu::ColorWrites::ALL })],
        }),
        primitive: Default::default(),
        depth_stencil: None,
        multisample: Default::default(),
        multiview: None,
        cache: None,
    });

    let mut configured = (0u32, 0u32);
    let mut atlas: Option<Atlas> = None;
    let mut bind: Option<wgpu::BindGroup> = None;
    let mut insts: Vec<Inst> = Vec::new();
    let mut spans: Vec<Span> = Vec::new();
    loop {
        // Wait for something to draw.
        let size = {
            let mut st = sh.st.lock();
            while !(st.closed || st.failed.is_some() || st.dirty && st.drawing()) {
                sh.wake.wait(&mut st);
            }
            if st.closed || st.failed.is_some() {
                return;
            }
            st.size
        };
        if size != configured {
            surface.configure(
                &device,
                &wgpu::SurfaceConfiguration {
                    usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
                    format,
                    width: size.0,
                    height: size.1,
                    present_mode: wgpu::PresentMode::Fifo,
                    alpha_mode: wgpu::CompositeAlphaMode::Opaque,
                    view_formats: vec![],
                    desired_maximum_frame_latency: 1,
                },
            );
            configured = size;
        }
        // The drawable first, then the state: whatever arrived while this
        // waited for the display still makes this frame.
        let t0 = std::time::Instant::now();
        let frame = match surface.get_current_texture() {
            Ok(f) => f,
            Err(_) => {
                configured = (0, 0);
                continue;
            }
        };
        let t1 = std::time::Instant::now();
        let (done, page, n, since) = {
            let mut st = sh.st.lock();
            let Some(style) = st.style else { continue };
            if atlas.as_ref().is_none_or(|a| a.generation != st.style_gen) {
                atlas = Some(Atlas::new(&device, &style, st.style_gen));
                bind = None;
            }
            let a = atlas.as_mut().unwrap();
            if !build(&st, &style, a, &mut fonts, &queue, &mut insts, &mut spans) {
                // The atlas is full: start a fresh one and build again.
                *a = Atlas::new(&device, &style, st.style_gen);
                bind = None;
                build(&st, &style, a, &mut fonts, &queue, &mut insts, &mut spans);
            }
            st.dirty = false;
            let a = atlas.as_ref().unwrap();
            queue.write_buffer(
                &ubuf,
                0,
                bytemuck::bytes_of(&Uni {
                    screen: [st.size.0 as f32, st.size.1 as f32],
                    slot: [a.slot.0 as f32, a.slot.1 as f32],
                    atlas: [(ACOLS * a.slot.0) as f32, (AROWS * a.slot.1) as f32],
                    cols: ACOLS as f32,
                    _p: 0.0,
                }),
            );
            (st.take_pending(), style.page, insts.len(), st.since.take())
        };
        let t2 = std::time::Instant::now();
        if bind.is_none() {
            let a = atlas.as_ref().unwrap();
            bind = Some(device.create_bind_group(&wgpu::BindGroupDescriptor {
                label: None,
                layout: &bgl,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: ubuf.as_entire_binding(),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::TextureView(&a.view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 2,
                        resource: wgpu::BindingResource::Sampler(&sampler),
                    },
                ],
            }));
        }
        if n > 0 {
            queue.write_buffer(&ibuf, 0, bytemuck::cast_slice(&insts[..n]));
        }
        let view = frame.texture.create_view(&Default::default());
        let mut enc = device.create_command_encoder(&Default::default());
        {
            let c = |v: u8| v as f64 / 255.0;
            let mut rp = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: None,
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    resolve_target: None,
                    depth_slice: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color {
                            r: c(page[0]),
                            g: c(page[1]),
                            b: c(page[2]),
                            a: 1.0,
                        }),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
            });
            rp.set_pipeline(&pipe);
            rp.set_bind_group(0, bind.as_ref().unwrap(), &[]);
            rp.set_vertex_buffer(0, ibuf.slice(..));
            for s in &spans {
                let (x, y, w, h) = s.clip;
                let w = w.min(configured.0.saturating_sub(x));
                let h = h.min(configured.1.saturating_sub(y));
                if w == 0 || h == 0 || s.range.is_empty() {
                    continue;
                }
                rp.set_scissor_rect(x, y, w, h);
                rp.draw(0..6, s.range.clone());
            }
        }
        queue.submit(Some(enc.finish()));
        frame.present();
        let t3 = std::time::Instant::now();
        let frames = done.len();
        crate::report(done);
        if crate::tracing() {
            let ms = |a: std::time::Instant, b: std::time::Instant| (b - a).as_secs_f64() * 1000.0;
            crate::trace(format_args!(
                "{:.1} frame acquire={:.2} build={:.2} present={:.2} report={:.2} insts={n} frames={frames} age={:.2}",
                crate::now_ms(),
                ms(t0, t1),
                ms(t1, t2),
                ms(t2, t3),
                ms(t3, std::time::Instant::now()),
                since.map_or(-1.0, |s| ms(s, t3)),
            ));
        }
    }
}
