use anyhow::Result;
use eframe::egui;
use windows_sys::Win32::{
    Foundation::{HWND, LPARAM, RECT, SIZE},
    Graphics::Dwm::*,
    UI::WindowsAndMessaging::*,
};

#[derive(Clone, Debug, PartialEq)]
pub struct Target {
    pub hwnd: usize,
    pub pid: u32,
    thread: u32,
    pub title: String,
}

impl Target {
    pub fn alive(&self) -> bool {
        let mut pid = 0;
        unsafe {
            self.hwnd != 0
                && GetWindowThreadProcessId(self.hwnd as HWND, &mut pid) == self.thread
                && pid == self.pid
                && pid != 0
        }
    }
    // Never persist an HWND, title or path. Do not select another window
    // of the same process just because its title happens to be similar.
    pub fn identity(&self) -> Option<String> {
        use sha2::{Digest, Sha256};
        use windows_sys::Win32::{Foundation::CloseHandle, System::Threading::*};
        if !self.alive() {
            return None;
        }
        let mut path = vec![0u16; 32768];
        let mut n = path.len() as u32;
        let mut class = [0u16; 256];
        let len = unsafe {
            let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, self.pid);
            if process.is_null() {
                return None;
            }
            let ok = QueryFullProcessImageNameW(process, 0, path.as_mut_ptr(), &mut n);
            CloseHandle(process);
            if ok == 0 {
                return None;
            }
            GetClassNameW(self.hwnd as HWND, class.as_mut_ptr(), class.len() as i32)
        };
        if len <= 0 || !self.alive() {
            return None;
        }
        let mut hash = Sha256::new();
        hash.update(String::from_utf16_lossy(&path[..n as usize]).to_lowercase());
        hash.update([0]);
        hash.update(String::from_utf16_lossy(&class[..len as usize]).as_bytes());
        hash.update([0]);
        hash.update(self.title.as_bytes());
        Some(format!("{:x}", hash.finalize()))
    }
    pub fn hidden(&self) -> bool {
        unsafe { IsIconic(self.hwnd as HWND) != 0 || IsWindowVisible(self.hwnd as HWND) == 0 }
    }
    pub fn client_size(&self) -> Option<(i32, i32)> {
        let mut r = RECT::default();
        (self.alive()
            && unsafe { GetClientRect(self.hwnd as HWND, &mut r) != 0 }
            && r.right >= 2
            && r.bottom >= 2)
            .then_some((r.right, r.bottom))
    }
    pub fn ready(&self) -> Result<()> {
        anyhow::ensure!(self.alive(), "Окно закрыто. Выбери другое приложение.");
        anyhow::ensure!(!self.hidden(), "Разверни выбранное окно перед захватом.");
        Ok(())
    }
    pub fn rect(&self) -> Option<RECT> {
        let mut r = RECT::default();
        (self.alive() && unsafe { GetWindowRect(self.hwnd as HWND, &mut r) != 0 }).then_some(r)
    }
}

unsafe extern "system" fn collect(hwnd: HWND, data: LPARAM) -> i32 {
    let mut pid = 0;
    let thread = GetWindowThreadProcessId(hwnd, &mut pid);
    if thread == 0
        || pid == std::process::id()
        || IsWindowVisible(hwnd) == 0
        || hwnd == GetShellWindow()
        || GetWindowLongW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_TOOLWINDOW != 0
    {
        return 1;
    }
    let mut cloaked = 0u32;
    DwmGetWindowAttribute(
        hwnd,
        DWMWA_CLOAKED as u32,
        (&mut cloaked as *mut u32).cast(),
        4,
    );
    if cloaked != 0 {
        return 1;
    }
    let mut name = [0u16; 512];
    let len = GetWindowTextW(hwnd, name.as_mut_ptr(), name.len() as i32);
    if len <= 0 {
        return 1;
    }
    let title = String::from_utf16_lossy(&name[..len as usize])
        .trim()
        .to_owned();
    if title.is_empty() || title == "Program Manager" {
        return 1;
    }
    let list = &mut *(data as *mut Vec<Target>);
    list.push(Target {
        hwnd: hwnd as usize,
        pid,
        thread,
        title,
    });
    1
}
pub fn restore(id: &str) -> Option<Target> {
    let mut found = enumerate()
        .into_iter()
        .filter(|w| w.identity().as_deref() == Some(id));
    let target = found.next()?;
    (found.next().is_none() && target.ready().is_ok()).then_some(target)
}

pub fn enumerate() -> Vec<Target> {
    let mut list = Vec::<Target>::new();
    unsafe {
        EnumWindows(Some(collect), (&mut list as *mut Vec<Target>) as LPARAM);
    }
    list
}

// DWM composites the previews directly onto our window. No desktop readback.
pub struct Preview(isize);
impl Preview {
    pub fn new(dest: usize, target: &Target) -> Option<Self> {
        let mut id = 0;
        if !target.alive()
            || unsafe { DwmRegisterThumbnail(dest as HWND, target.hwnd as HWND, &mut id) } < 0
        {
            return None;
        }
        Some(Self(id))
    }
    pub fn show(&self, area: egui::Rect, clip: egui::Rect, scale: f32) -> bool {
        let mut size = SIZE::default();
        if unsafe { DwmQueryThumbnailSourceSize(self.0, &mut size) } < 0
            || size.cx <= 0
            || size.cy <= 0
        {
            return false;
        }
        let src = egui::vec2(size.cx as f32, size.cy as f32);
        let factor = (area.width() / src.x).min(area.height() / src.y);
        let full = egui::Rect::from_center_size(area.center(), src * factor);
        let dest = full.intersect(clip);
        let mut props = DWM_THUMBNAIL_PROPERTIES {
            dwFlags: DWM_TNP_VISIBLE,
            ..Default::default()
        };
        if dest.is_positive() {
            props.fVisible = 1;
            props.dwFlags |= DWM_TNP_RECTDESTINATION | DWM_TNP_RECTSOURCE;
            let rect = |r: egui::Rect, k: f32| RECT {
                left: (r.left() * k).round() as i32,
                top: (r.top() * k).round() as i32,
                right: (r.right() * k).round() as i32,
                bottom: (r.bottom() * k).round() as i32,
            };
            props.rcDestination = rect(dest, scale);
            props.rcSource = rect(dest.translate(-full.min.to_vec2()), 1. / factor);
        }
        unsafe { DwmUpdateThumbnailProperties(self.0, &props) >= 0 }
    }
}
impl Drop for Preview {
    fn drop(&mut self) {
        unsafe {
            DwmUnregisterThumbnail(self.0);
        }
    }
}
