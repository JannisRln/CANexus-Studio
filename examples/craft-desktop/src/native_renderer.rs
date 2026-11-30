#[cfg(windows)]
pub(crate) fn configure_renderer(options: &mut eframe::NativeOptions) {
    let mut setup = eframe::egui_wgpu::WgpuSetupCreateNew::without_display_handle();
    setup.instance_descriptor.backends = wgpu::Backends::DX12;
    options.wgpu_options.wgpu_setup = eframe::egui_wgpu::WgpuSetup::CreateNew(setup);
}

#[cfg(not(windows))]
pub(crate) fn configure_renderer(_: &mut eframe::NativeOptions) {}
