//! Windows 亚克力材质：通过 WinRT `HostBackdropBrush` 实现实时模糊。
//!
//! - `vendor/gpui` 已将 Windows 合成层改为 WinRT `Compositor` 视觉树，
//!   `WindowBackgroundAppearance::Blurred` 对应打开 `DWMWA_USE_HOSTBACKDROPBRUSH`
//!   及底层 `HostBackdropBrush` `SpriteVisual`，并与上层内容共享圆角几何裁剪。
//! - 节能模式或「透明效果」关闭时系统会把 backdrop 降级成不透明纯色，
//!   由 [`transparency_available`] 每 1.5s 检测并通知面板自动回落为不透明主题色。

use anyhow::Result;
use gpui::{Rgba, Window, WindowBackgroundAppearance};

/// 打开亚克力（底层 `HostBackdropBrush` + 补偿后的 WinUI Luminosity 亮度压制）。
///
/// GPUI 上层还会用 `opacity` 对 `bg` 做一次 `SourceOver` 混合（相当于已经贡献了 `opacity`
/// 的亮度压制），若底层再直接给 `0.68..0.96`，两层叠乘会变成 `0.87+` 导致偏黑太重。
/// 因此这里先按总目标亮度压制减去上层 `opacity` 的贡献：
/// `lum_winrt = (target_lum - opacity) / (1 - opacity)`（并留一点保底压暗白底），
/// 这样最终叠加出来的通透度与亮度就和 Windows Terminal（WinUI `AcrylicBrush`）一致。
pub fn enable(window: &Window, bg: Rgba, opacity: f32) -> Result<()> {
    let opacity = opacity.clamp(0.0, 1.0);
    // WinUI 自动映射的等效总亮度压制（微幅提高底限让 0.60 在纯白下也不发灰）
    let target_lum = (opacity * 0.88 + 0.15).clamp(0.72, 0.96);
    let lum_winrt = if opacity >= 0.99 {
        0.0
    } else {
        ((target_lum - opacity) / (1.0 - opacity)).clamp(0.18, 0.85)
    };
    window.set_backdrop_luminosity(Some(Rgba {
        a: lum_winrt,
        ..bg
    }));
    window.set_background_appearance(WindowBackgroundAppearance::Blurred);
    Ok(())
}

/// 关闭亚克力（退回普通透明层，由 GPUI 自己画不透明底色）。
pub fn disable(window: &Window) -> Result<()> {
    window.set_backdrop_luminosity(None);
    window.set_background_appearance(WindowBackgroundAppearance::Transparent);
    Ok(())
}

/// 系统当前能不能真的给窗口做亚克力。
///
/// 三种情况下 DWM 会**静默降级成不透明的深/浅底色**：
/// - 设置 → 个性化 → 颜色 → 关掉「透明效果」
/// - 节电模式（Battery Saver）：`SystemStatusFlag == 1`
/// - Win11「节能模式」（Energy Saver）：`EnergySaverState == 1`，它和 `:set`
///   里那个同名开关是**同一个来源**（`energy_saver_get_combined.ps1`）
///
/// 降级后如果面板还按半透明画，`#272e33` 叠在黑底上就变成了近黑，
/// 而不是正常的灰。所以每秒钟轮询一次，不可用时自己铺不透明底色。
///
/// **别看电源计划**：本机活动计划恒为「节能」（`a1841308-…`），跟用户认识的
/// 「节能模式」开关不是一回事，拿它判断会永远判成不可用、亚克力再也回不来。
pub fn transparency_available() -> bool {
    transparency_setting() && !battery_saver() && !energy_saver()
}

/// Win11「节能模式」（Energy Saver）开着没有。
///
/// `HKLM\SYSTEM\CurrentControlSet\Control\Power\EnergySaverState`：`1` = 开，
/// 其它值（实测关的时候是 `2`）= 关。读不到就当没开。
fn energy_saver() -> bool {
    use windows::Win32::System::Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD, RegGetValueW};
    use windows::core::w;

    let mut value: u32 = 0;
    let mut size = std::mem::size_of::<u32>() as u32;
    let status = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            w!(r"SYSTEM\CurrentControlSet\Control\Power"),
            w!("EnergySaverState"),
            RRF_RT_REG_DWORD,
            None,
            Some(&mut value as *mut _ as *mut _),
            Some(&mut size),
        )
    };
    status.is_ok() && value == 1
}

/// `HKCU\...\Themes\Personalize\EnableTransparency`（读不到就当开着）
fn transparency_setting() -> bool {
    use windows::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW};
    use windows::core::w;

    let mut value: u32 = 1;
    let mut size = std::mem::size_of::<u32>() as u32;
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize"),
            w!("EnableTransparency"),
            RRF_RT_REG_DWORD,
            None,
            Some(&mut value as *mut _ as *mut _),
            Some(&mut size),
        )
    };
    status.is_err() || value != 0
}

/// 节能模式是否开启（`SYSTEM_POWER_STATUS::SystemStatusFlag == 1`）
fn battery_saver() -> bool {
    use windows::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};

    let mut status = SYSTEM_POWER_STATUS::default();
    unsafe { GetSystemPowerStatus(&mut status) }.is_ok() && status.SystemStatusFlag == 1
}
