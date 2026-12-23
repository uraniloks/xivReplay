use windows::{
    core::{w, HSTRING},
    Win32::{
        Foundation::{ERROR_CANCELLED, HWND},
        System::Com::{
            CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_INPROC_SERVER,
            COINIT_APARTMENTTHREADED,
        },
        UI::Shell::{
            FileOpenDialog, IFileOpenDialog, IShellItem, SHCreateItemFromParsingName,
            FOS_FORCEFILESYSTEM, FOS_NOCHANGEDIR, FOS_PATHMUSTEXIST, FOS_PICKFOLDERS,
            SIGDN_FILESYSPATH,
        },
    },
};

/// Run on the window thread so the native picker stays modal to the app.
pub fn choose(owner: usize, initial: &str) -> windows::core::Result<Option<String>> {
    unsafe {
        CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()?;
        let result = show_dialog(HWND(owner as *mut _), initial);
        CoUninitialize();
        result
    }
}

fn show_dialog(owner: HWND, initial: &str) -> windows::core::Result<Option<String>> {
    unsafe {
        let dialog: IFileOpenDialog =
            CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)?;
        dialog.SetOptions(
            dialog.GetOptions()?
                | FOS_PICKFOLDERS
                | FOS_FORCEFILESYSTEM
                | FOS_PATHMUSTEXIST
                | FOS_NOCHANGEDIR,
        )?;
        dialog.SetTitle(w!("Куда сохранять записи и откаты?"))?;
        let folder: windows::core::Result<IShellItem> =
            SHCreateItemFromParsingName(&HSTRING::from(initial), None);
        if let Ok(folder) = folder {
            let _ = dialog.SetFolder(&folder);
        }
        if let Err(error) = dialog.Show(Some(owner)) {
            if error.code() == ERROR_CANCELLED.to_hresult() {
                return Ok(None);
            }
            return Err(error);
        }
        let name = dialog.GetResult()?.GetDisplayName(SIGDN_FILESYSPATH)?;
        let path = name.to_string();
        CoTaskMemFree(Some(name.as_ptr().cast()));
        Ok(Some(path?))
    }
}
