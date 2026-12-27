use super::Settings;
use anyhow::{anyhow, ensure, Context, Result};
use rusty_nvenc::{
    Config, D3d11Device, D3d11Texture, Encoder, MultiPass, Preset, RateControl, Tuning,
};
use windows::core::{s, Interface, PCSTR};
use windows::Win32::{
    Foundation::HMODULE,
    Graphics::{
        Direct3D::{Fxc::D3DCompile, D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0},
        Direct3D11::*,
        Dxgi::{Common::*, *},
    },
};

pub(super) struct Surface {
    texture: ID3D11Texture2D,
    planes: [Option<ID3D11UnorderedAccessView>; 2],
    pub encoder_input: D3d11Texture,
}

pub(super) struct Input {
    pub texture: ID3D11Texture2D,
    view: [Option<ID3D11ShaderResourceView>; 1],
}

pub(super) struct Gpu {
    pub context: ID3D11DeviceContext,
    pub device: ID3D11Device,
    pub adapter: IDXGIAdapter1,

    pub settings: Settings,
}

fn shader(device: &ID3D11Device) -> Result<ID3D11ComputeShader> {
    let source = include_bytes!("convert.hlsl");
    let (mut blob, mut errors) = (None, None);
    // SAFETY: byte lengths describe immutable embedded source and the compiler's
    // returned blob. No files or third-party include callbacks are resolved.
    unsafe {
        if let Err(e) = D3DCompile(
            source.as_ptr().cast(),
            source.len(),
            PCSTR::null(),
            None,
            None,
            s!("main"),
            s!("cs_5_0"),
            0,
            0,
            &mut blob,
            Some(&mut errors),
        ) {
            let message = errors
                .map(|msg| {
                    String::from_utf8_lossy(std::slice::from_raw_parts(
                        msg.GetBufferPointer().cast(),
                        msg.GetBufferSize(),
                    ))
                    .into_owned()
                })
                .unwrap_or_default();
            return Err(anyhow!("HDR shader: {e} {message}"));
        }
        let blob = blob.context("missing compiled shader")?;
        let mut result = None;
        device.CreateComputeShader(
            std::slice::from_raw_parts(blob.GetBufferPointer().cast(), blob.GetBufferSize()),
            None,
            Some(&mut result),
        )?;
        result.context("missing compute shader")
    }
}

impl Gpu {
    pub fn new(settings: Settings, phase: &[u32; 64]) -> Result<Self> {
        // SAFETY: all COM output slots start empty, the adapter comes from DXGI,
        // and this worker thread exclusively owns the immediate context.
        unsafe {
            let factory: IDXGIFactory1 = CreateDXGIFactory1()?;
            let adapter = factory.EnumAdapters1(settings.adapter)?;
            ensure!(
                adapter.GetDesc1()?.VendorId == 0x10de,
                "display is not on NVIDIA"
            );
            let (mut device, mut context) = (None, None);
            D3D11CreateDevice(
                &adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                Some(&[D3D_FEATURE_LEVEL_11_0]),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )?;
            let device = device.context("missing D3D11 device")?;
            let context = context.context("missing immediate context")?;
            let program = shader(&device)?;
            let mut params = None;
            let mut values = [0u32; 68];
            values[..3].copy_from_slice(&[
                settings.width,
                settings.height,
                settings.white_scale.to_bits(),
            ]);
            values[4..].copy_from_slice(phase);
            device.CreateBuffer(
                &D3D11_BUFFER_DESC {
                    ByteWidth: std::mem::size_of_val(&values) as u32,
                    Usage: D3D11_USAGE_IMMUTABLE,
                    BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                    ..Default::default()
                },
                Some(&D3D11_SUBRESOURCE_DATA {
                    pSysMem: values.as_ptr().cast(),
                    ..Default::default()
                }),
                Some(&mut params),
            )?;
            context.CSSetShader(&program, None);
            context.CSSetConstantBuffers(0, Some(&[params]));
            Ok(Self {
                context,
                device,
                adapter,
                settings,
            })
        }
    }

    // Only the color check and copy-only drivers need owned FP16 storage.
    pub fn input(&self) -> windows::core::Result<Input> {
        let mut texture = None;
        let mut view = [None];
        // SAFETY: valid device and matching texture/SRV format.
        unsafe {
            self.device.CreateTexture2D(
                &texture_desc(
                    self.settings,
                    DXGI_FORMAT_R16G16B16A16_FLOAT,
                    D3D11_BIND_SHADER_RESOURCE,
                ),
                None,
                Some(&mut texture),
            )?;
            let texture = texture.ok_or_else(windows::core::Error::empty)?;
            self.device
                .CreateShaderResourceView(&texture, None, Some(&mut view[0]))?;
            Ok(Input { texture, view })
        }
    }

    pub fn bind(&self, input: &Input) {
        // SAFETY: input is owned by this device and retained through dispatch.
        unsafe {
            self.context.CSSetShaderResources(0, Some(&input.view));
        }
    }

    pub fn output(&self) -> Result<Surface> {
        let mut texture = None;
        // SAFETY: both writable views alias separate planes of the same
        // NV12 texture. NVENC holds its own COM reference to the resource.
        unsafe {
            self.device
                .CreateTexture2D(
                    &texture_desc(self.settings, DXGI_FORMAT_NV12, D3D11_BIND_UNORDERED_ACCESS),
                    None,
                    Some(&mut texture),
                )
                .context("NV12 surface")?;
            let texture = texture.context("missing NV12 surface")?;
            let mut planes = [None, None];
            for (slot, format) in planes
                .iter_mut()
                .zip([DXGI_FORMAT_R8_UNORM, DXGI_FORMAT_R8G8_UNORM])
            {
                self.device
                    .CreateUnorderedAccessView(
                        &texture,
                        Some(&D3D11_UNORDERED_ACCESS_VIEW_DESC {
                            Format: format,
                            ViewDimension: D3D11_UAV_DIMENSION_TEXTURE2D,
                            Anonymous: D3D11_UNORDERED_ACCESS_VIEW_DESC_0 {
                                Texture2D: D3D11_TEX2D_UAV { MipSlice: 0 },
                            },
                        }),
                        Some(slot),
                    )
                    .context("NV12 plane view")?;
            }
            let encoder_input = D3d11Texture::from_raw(texture.as_raw())?;
            Ok(Surface {
                texture,
                planes,
                encoder_input,
            })
        }
    }

    pub fn convert(&self, output: &Surface) {
        // SAFETY: two valid UAV slots. Unbind before handing off to the encoder.
        unsafe {
            self.context
                .CSSetUnorderedAccessViews(0, 2, Some(output.planes.as_ptr()), None);
            self.context.Dispatch(
                self.settings.width.div_ceil(32),
                self.settings.height.div_ceil(32),
                1,
            );
            self.context
                .CSSetUnorderedAccessViews(0, 2, Some([None, None].as_ptr()), None);
            // Release the direct view before the next ReleaseFrame.
            self.context.CSSetShaderResources(0, Some(&[None]));
        }
    }

    pub fn encoder(&self) -> Result<Encoder> {
        let s = self.settings;
        let mut config = Config::h264(s.width, s.height);
        config.frame_rate = (s.fps, 1);
        // Match the existing single-pass h264_nvenc P3 live profile.
        config.profile = rusty_nvenc::Profile::H264Main;
        config.preset = Preset::P3;
        config.tuning = Tuning::LowLatency;
        config.rate_control = RateControl::constant_quality(s.quality);
        config.gop_length = Some(s.fps);
        config.b_frames = Some(0);
        config.multi_pass = Some(MultiPass::Disabled);
        config.color = Some(rusty_nvenc::ColorDescription::BT709);
        config.completion_events = true;
        config.output_delay = Some(2);
        // SAFETY: from_raw adds a reference to our live device.
        let device = unsafe { D3d11Device::from_raw(self.device.as_raw()) }?;
        Ok(Encoder::with_d3d11(&config, &device)?)
    }
}

fn texture_desc(s: Settings, format: DXGI_FORMAT, bind: D3D11_BIND_FLAG) -> D3D11_TEXTURE2D_DESC {
    D3D11_TEXTURE2D_DESC {
        Width: s.width,
        Height: s.height,
        MipLevels: 1,
        ArraySize: 1,
        Format: format,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: bind.0 as u32,
        ..Default::default()
    }
}

impl Gpu {
    pub(super) fn upload(&self, input: &Input, bytes: &[u8], height: u32) {
        let s = self.settings;
        assert!(height <= s.height);
        assert_eq!(bytes.len(), (s.width * height * 8) as usize);
        let region = D3D11_BOX {
            left: 0,
            top: 0,
            front: 0,
            right: s.width,
            bottom: height,
            back: 1,
        };
        // SAFETY: the length check covers every row of the packed RGBA16F source.
        unsafe {
            self.context.UpdateSubresource(
                &input.texture,
                0,
                Some(&region),
                bytes.as_ptr().cast(),
                s.width * 8,
                0,
            )
        }
        self.bind(input);
    }

    /// Check both planes, white scaling, signal range and component order on
    /// this driver before opening the desktop. Only a synthetic strip is read.
    pub(super) fn check_color(&self, target: &Surface) -> Result<()> {
        const ROWS: u32 = 16;
        const PATCHES: [[u16; 3]; 8] = [
            [0; 3],
            [0x3800; 3], // 0.5
            [0x3c00; 3], // 1
            [0x4400; 3], // 4
            [0x3c00, 0, 0],
            [0, 0x3800, 0],
            [0, 0, 0x3c00],
            [0x4200, 0x3400, 0x3800], // 3, 0.25, 0.5
        ];
        let w = self.settings.width as usize;
        let mut row = Vec::with_capacity(w * 8);
        for x in 0..w {
            let [r, g, b] = PATCHES[(x / 16) % PATCHES.len()];
            for channel in [r, g, b, 0x3c00] {
                row.extend(channel.to_le_bytes());
            }
        }
        let input = self.input()?;
        self.upload(&input, &row.repeat(ROWS as usize), ROWS);
        self.convert(target);
        let pixels = self.readback(target, ROWS)?;
        for (i, patch) in PATCHES.into_iter().enumerate() {
            let [r, g, b] = patch.map(|v| {
                // These exact half-float inputs are either zero or normal.
                let linear = if v == 0 {
                    0.0
                } else {
                    f32::from_bits((u32::from(v) << 13) + (112 << 23))
                };
                let black = 0.001_f32.powf(1.0 / 2.4);
                ((linear * self.settings.white_scale).powf(1.0 / 2.4) - black) / (1.0 - black)
            });
            let y = 0.2126 * r + 0.7152 * g + 0.0722 * b;
            let x = i * 16 + 8;
            let uv = w * (ROWS as usize + 3) + x;
            for (offset, value, max) in [
                (w * 6 + x, 16.0 + 219.0 * y, 235.0),
                (uv, 128.0 + 112.0 * (b - y) / 0.9278, 240.0),
                (uv + 1, 128.0 + 112.0 * (r - y) / 0.7874, 240.0),
            ] {
                ensure!(
                    pixels[offset].abs_diff(value.round().clamp(16.0, max) as u8) <= 1,
                    "HDR color check failed at patch {i}, sample {offset}"
                );
            }
        }
        Ok(())
    }

    #[cfg(test)]
    pub(super) fn verify_swatch(
        &self,
        surface: &Surface,
        height: u32,
        expected: &[u8],
    ) -> Result<()> {
        let s = self.settings;
        ensure!(
            height <= s.height
                && height.is_multiple_of(2)
                && expected.len() == (s.width * height * 3 / 2) as usize,
            "bad reference dimensions"
        );
        let bytes = self.readback(surface, height)?;
        for (idx, (a, b)) in bytes.iter().zip(expected).enumerate() {
            ensure!(
                a.abs_diff(*b) <= 1,
                "HDR calibration missed reference at sample {idx}: {a} vs {b}"
            );
        }
        Ok(())
    }

    fn readback(&self, surface: &Surface, height: u32) -> Result<Vec<u8>> {
        let s = self.settings;
        let mut desc = texture_desc(s, DXGI_FORMAT_NV12, D3D11_BIND_FLAG(0));
        desc.Usage = D3D11_USAGE_STAGING;
        desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
        let mut stage = None;
        // SAFETY: only the generated swatch stages pixels, before a desktop
        // has been opened. Both NV12 planes use RowPitch. No view escapes Unmap.
        unsafe {
            self.device.CreateTexture2D(&desc, None, Some(&mut stage))?;
            let stage = stage.context("no staging texture")?;
            self.context.CopyResource(&stage, &surface.texture);
            let mut map = D3D11_MAPPED_SUBRESOURCE::default();
            self.context
                .Map(&stage, 0, D3D11_MAP_READ, 0, Some(&mut map))?;
            let mut bytes = Vec::with_capacity((s.width * height * 3 / 2) as usize);
            for y in (0..height).chain(s.height..s.height + height / 2) {
                let row = map.pData.cast::<u8>().add((map.RowPitch * y) as usize);
                bytes.extend_from_slice(std::slice::from_raw_parts(row, s.width as usize));
            }
            self.context.Unmap(&stage, 0);
            Ok(bytes)
        }
    }
}

impl Gpu {
    pub fn duplicate(&self, monitor: &str) -> Result<Desktop> {
        // SAFETY: only duplicate the requested monitor, on the adapter that
        // created this device. Never reinterpret SDR, PQ or rotated pixels.
        unsafe {
            let output: IDXGIOutput6 = self.adapter.EnumOutputs(self.settings.output)?.cast()?;
            let desc = output.GetDesc1()?;
            let name = String::from_utf16_lossy(
                desc.DeviceName
                    .split(|&u| u == 0)
                    .next()
                    .unwrap_or_default(),
            );
            ensure!(name.eq_ignore_ascii_case(monitor), "monitor has changed");
            ensure!(
                desc.ColorSpace == DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020,
                "desktop no longer in HDR mode"
            );
            let duplication = output.DuplicateOutput1(
                &self.device,
                0,
                &[DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_FORMAT_B8G8R8A8_UNORM],
            )?;
            let actual = duplication.GetDesc();
            ensure!(
                actual.ModeDesc.Format == DXGI_FORMAT_R16G16B16A16_FLOAT
                    && actual.ModeDesc.Width == self.settings.width
                    && actual.ModeDesc.Height == self.settings.height
                    && actual.Rotation == DXGI_MODE_ROTATION_IDENTITY,
                "desktop format changed"
            );
            Ok(Desktop {
                duplication,
                acquired: false,
                direct: None,
                scratch: None,
            })
        }
    }

    pub fn repeat(&self, src: &Surface, dst: &Surface) {
        // SAFETY: the resources are different slots from the same pool.
        unsafe {
            self.context.CopyResource(&dst.texture, &src.texture);
        }
    }
}

pub(super) struct Desktop {
    duplication: IDXGIOutputDuplication,
    acquired: bool,
    direct: Option<bool>,
    scratch: Option<Input>,
}

impl Desktop {
    fn release(&mut self) -> windows::core::Result<()> {
        if std::mem::take(&mut self.acquired) {
            // SAFETY: exactly one release for each successful acquire.
            unsafe {
                self.duplication.ReleaseFrame()?;
            }
        }
        Ok(())
    }

    pub fn grab(&mut self, gpu: &Gpu, timeout: u32) -> windows::core::Result<bool> {
        // DXGI accumulates changes while the consumer owns the desktop.
        // Release only immediately before requesting the next image.
        self.release()?;
        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut resource = None;
        // SAFETY: valid output slots. Conversion or a copy is queued before ReleaseFrame.
        // A format/size change invalidates this duplication instead of
        // changing the format of a resource under a running session.
        unsafe {
            if let Err(err) = self
                .duplication
                .AcquireNextFrame(timeout, &mut info, &mut resource)
            {
                if err.code() == DXGI_ERROR_WAIT_TIMEOUT {
                    return Ok(false);
                }
                return Err(err);
            }
            self.acquired = true;
            if info.LastPresentTime == 0 {
                return Ok(false);
            }
            let frame: ID3D11Texture2D =
                resource.ok_or_else(windows::core::Error::empty)?.cast()?;
            // On shader-readable duplication surfaces sample the original
            // FP16 texture directly. At 1440p60 this avoids copying 1.65 GiB
            // per second. Some display drivers expose copy-only resources.
            if self.direct != Some(false) {
                let mut desc = D3D11_TEXTURE2D_DESC::default();
                frame.GetDesc(&mut desc);
                let mut view = None;
                let supported = desc.BindFlags & D3D11_BIND_SHADER_RESOURCE.0 as u32 != 0
                    && gpu
                        .device
                        .CreateShaderResourceView(&frame, None, Some(&mut view))
                        .is_ok()
                    && view.is_some();
                if self.direct != Some(supported) {
                    eprintln!("tc.direct={supported}");
                    self.direct = Some(supported);
                }
                if supported {
                    gpu.context.CSSetShaderResources(0, Some(&[view]));
                    return Ok(true);
                }
            }
            let scratch = match &self.scratch {
                Some(img) => img,
                None => self.scratch.insert(gpu.input()?),
            };
            gpu.context.CopyResource(&scratch.texture, &frame);
            gpu.bind(scratch);
        }
        Ok(true)
    }
}

impl Drop for Desktop {
    fn drop(&mut self) {
        let _ = self.release();
    }
}
