//! Curated built-in Windows 11 window rules for daily-driver reliability.
//!
//! User `[[rules]]` in `config.toml` always run first, so any built-in `float` rule can be
//! overridden with `action = "tile"`.

use crate::config::RuleAction;

/// System shell / overlay Win32 window classes that must NEVER be tiled or touched.
pub const IGNORED_CLASSES: &[&str] = &[
    "Shell_TrayWnd",
    "Shell_SecondaryTrayWnd",
    "Progman",
    "WorkerW",
    "DV2ControlHost",
    "MsgrIMEWindowClass",
    "SysShadow",
    "Button",
    "Windows.UI.Core.CoreWindow",
    "Xaml_WindowedPopupClass",
    "TopLevelWindowForOverflowXamlIsland",
    "NotifyIconOverflowWindow",
    "ForegroundStaging",
    "ApplicationManager_DesktopShellWindow",
    "MultitaskingViewFrame",
    "TaskListThumbnailWnd",
    "Windows.UI.Input.InputSite.WindowClass",
    "CEF-OSC-WIDGET", // NVIDIA GeForce / App overlay
    "SpaceWinFlyout",
    "SpaceWinActionHud",
    "SpaceWinPreviewOverlay",
    "SpaceWinDaemonHost",
];

/// Executables ignored completely (never tiled, never moved, never recorded).
pub const IGNORED_EXES: &[&str] = &[
    "spacewin.exe",
    "spacewin-daemon.exe",
    "searchhost.exe",
    "searchapp.exe",
    "startmenuexperiencehost.exe",
    "shellexperiencehost.exe",
    "shellhost.exe",
    "lockapp.exe",
    "textinputhost.exe",
    "gamebar.exe",
    "gamebarftserver.exe",
    "nvidia overlay.exe",
    "rtss.exe",
    "raycast.exe",
    "raycast.uiaccess.exe",
    "powertoys.powerlauncher.exe",
    "powertoys.colorpickerui.exe",
    "powertoys.peek.ui.exe",
    "powertoys.cropandlock.exe",
    "powertoys.measuretoolui.exe",
    "powertoys.quickaccess.exe",
    "powertoys.fancyzones.exe",
    "powertoys.fancyzoneseditor.exe",
    "powertoys.cmdpal.ui.exe",
    "yasb.exe",
    "zebar.exe",
    "tacky-borders.exe",
];

/// Utilities, dialogs, and small companions floated by default (matching Spaceman's utility floats).
pub const FLOATING_EXES: &[&str] = &[
    "calculatorapp.exe",
    "calc.exe",
    "snippingtool.exe",
    "screenclippinghost.exe",
    "taskmgr.exe",
    "1password.exe",
    "tailscale-ipn.exe",
    "tailscale.exe",
    // System dialogs & installers:
    "msiexec.exe",
    "consent.exe",
    "credentialuibroker.exe",
    "rundll32.exe",
    "mmc.exe",
    "regedit.exe",
    "powertoys.settings.exe",
    "lenovolegiontoolkit.exe",
    "apollo.exe",
    "sunshine.exe",
];

/// Standard Win32 dialog/progress classes floated by default.
pub const FLOATING_CLASSES: &[&str] = &[
    "#32770",                // Standard Win32 dialog (Open/Save/Properties/Confirm)
    "OperationStatusWindow", // Explorer file copy/move progress dialog
    "TaskDialog",
    "TApplication",
    "Qt5QWindowToolSaveBits",
    "Qt6QWindowToolSaveBits",
];

/// Evaluate built-in Windows 11 rules when no user rule matched.
#[must_use]
pub fn default_rule_for(
    exe: &str,
    class: &str,
    title: &str,
    aumid: Option<&str>,
) -> Option<RuleAction> {
    if IGNORED_CLASSES.contains(&class) {
        return Some(RuleAction::Ignore);
    }
    if IGNORED_EXES.iter().any(|e| exe.eq_ignore_ascii_case(e)) {
        return Some(RuleAction::Ignore);
    }
    if FLOATING_CLASSES.contains(&class) {
        return Some(RuleAction::Float);
    }
    if FLOATING_EXES.iter().any(|e| exe.eq_ignore_ascii_case(e)) {
        return Some(RuleAction::Float);
    }

    let title_l = title.to_ascii_lowercase();

    // Browser / media Picture-in-Picture overlays always float.
    if title_l == "picture-in-picture" || title_l == "picture in picture" {
        return Some(RuleAction::Float);
    }

    // Steam spawns many small auxiliary windows from steamwebhelper.exe; only tile main "Steam".
    if exe.eq_ignore_ascii_case("steamwebhelper.exe") || exe.eq_ignore_ascii_case("steam.exe") {
        let is_main = title_l == "steam" || title_l == "steam big picture mode";
        if !is_main {
            return Some(RuleAction::Float);
        }
    }

    // Discord / Slack / Electron tiny updater splash screens float until main window loads.
    if (exe.eq_ignore_ascii_case("discord.exe") || exe.eq_ignore_ascii_case("update.exe"))
        && (title_l.contains("updater") || title_l.is_empty())
    {
        return Some(RuleAction::Float);
    }

    // UWP Calculator / Snipping Tool / Quick Settings via AUMID (even when wrapped in ApplicationFrameHost).
    if let Some(id) = aumid {
        let id_l = id.to_ascii_lowercase();
        if id_l.contains("windowscalculator")
            || id_l.contains("screensketch")
            || id_l.contains("windowsalarms")
            || id_l.contains("stickynotes")
        {
            return Some(RuleAction::Float);
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_and_utility_rules_match() {
        assert_eq!(
            default_rule_for("explorer.exe", "Shell_TrayWnd", "", None),
            Some(RuleAction::Ignore)
        );
        assert_eq!(
            default_rule_for("1Password.exe", "Chrome_WidgetWin_1", "1Password", None),
            Some(RuleAction::Float)
        );
        assert_eq!(
            default_rule_for("steamwebhelper.exe", "SDL_app", "Friends List", None),
            Some(RuleAction::Float)
        );
        assert_eq!(
            default_rule_for("steamwebhelper.exe", "SDL_app", "Steam", None),
            None
        );
        assert_eq!(
            default_rule_for("chrome.exe", "Chrome_WidgetWin_1", "Picture-in-Picture", None),
            Some(RuleAction::Float)
        );
    }
}
