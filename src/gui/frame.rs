//! 窗口外观：WinRT 圆角裁剪 + 置顶。
//!
//! 历史上的 DWM `SetWindowCompositionAttribute`（SWCA）亚克力只按矩形铺底，无法贴合
//! 圆角，且 Win11 系统圆角会自带无法去掉的 1~2px 灰边。
//!
//! 现在 `vendor/gpui` 已改用 WinRT `Compositor` 视觉树（`HostBackdropBrush` + SwapChain），
//! 根 `ContainerVisual` 挂 `CompositionGeometricClip(CompositionRoundedRectangleGeometry)`
//! 统一裁剪底层的亚克力和上层的内容，因此窗口圆角与亚克力边缘完全贴合、零溢出。
//! 这里同时显式设置 `DWMWCP_DONOTROUND` 关闭 DWM 自带系统圆角，避免系统在圆角外画灰框。

use anyhow::{Result, bail};
use gpui::{Window, px};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use windows_sys::Win32::{
    Foundation::HWND,
    Graphics::Dwm::{DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_DONOTROUND, DwmSetWindowAttribute},
    UI::WindowsAndMessaging::{
        HWND_TOPMOST, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SetWindowPos,
    },
};

/// 窗口创建后调一次：关掉 DWM 系统圆角 + 设 WinRT 圆角裁剪 + 置顶。
pub fn apply(window: &Window, always_on_top: bool, rounded: bool) -> Result<()> {
    let hwnd = hwnd(window)?;

    // 显式关闭 DWM 系统圆角：圆角与抗锯齿裁剪统一由 WinRT CompositionGeometricClip 负责，
    // 否则 Win11 会在四角叠加系统 8px 圆角及 1px 浅灰描边。
    let square = DWMWCP_DONOTROUND;
    unsafe {
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE as u32,
            &square as *const _ as *const core::ffi::c_void,
            std::mem::size_of_val(&square) as u32,
        );
    }

    window.set_corner_radius(rounded.then_some(px(super::style::WINDOW_RADIUS)));

    if always_on_top {
        let ok = unsafe {
            SetWindowPos(
                hwnd,
                HWND_TOPMOST,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            )
        };
        if ok == 0 {
            bail!("SetWindowPos(HWND_TOPMOST) 返回 0");
        }
        crate::tray::log("[tupa-gui] 置顶已设置");
    }
    Ok(())
}

fn hwnd(window: &Window) -> Result<HWND> {
    let handle = HasWindowHandle::window_handle(window)
        .map_err(|error| anyhow::anyhow!("拿不到原生窗口句柄：{error:?}"))?;
    match handle.as_raw() {
        RawWindowHandle::Win32(win32) => Ok(win32.hwnd.get() as HWND),
        _ => bail!("不是 Win32 窗口"),
    }
}
