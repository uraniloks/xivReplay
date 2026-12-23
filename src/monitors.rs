use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIFactory1};

#[derive(Clone, Debug)]
pub struct Monitor {
    pub adapter: u32,
    pub output: u32,
    pub label: String,
    pub rect: [i32; 4],
    pub vendor_id: u32,
}
pub fn enumerate() -> anyhow::Result<Vec<Monitor>> {
    let mut result = Vec::new();
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1()?;
        let mut ai = 0;
        while let Ok(adapter) = factory.EnumAdapters1(ai) {
            let desc = adapter.GetDesc1()?;
            let gpu = String::from_utf16_lossy(&desc.Description)
                .trim_end_matches('\0')
                .to_string();
            let mut oi = 0;
            while let Ok(output) = adapter.EnumOutputs(oi) {
                let d = output.GetDesc()?;
                if d.AttachedToDesktop.as_bool() {
                    let name = String::from_utf16_lossy(&d.DeviceName)
                        .trim_end_matches('\0')
                        .replace("\\\\.\\", "");
                    let r = d.DesktopCoordinates;
                    result.push(Monitor {
                        adapter: ai,
                        output: oi,
                        rect: [r.left, r.top, r.right, r.bottom],
                        vendor_id: desc.VendorId,
                        label: format!(
                            "{}  ·  {} × {}  ·  {}",
                            name,
                            r.right - r.left,
                            r.bottom - r.top,
                            gpu
                        ),
                    });
                }
                oi += 1;
            }
            ai += 1;
        }
    }
    anyhow::ensure!(
        !result.is_empty(),
        "Windows не обнаружила подключённые мониторы"
    );
    Ok(result)
}
