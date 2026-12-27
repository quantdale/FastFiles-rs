//! Shared Win32 path, formatting, and known-folder helpers for `ff_ui::shell`.

use ff_ui_core::explorer_types::{ExplorerFileItem, SearchMatchTier};
use ff_ui_core::seams::display_path::strip_display_path_prefix;
use ff_ui_win32::extended_path::extended_length_path_wide;
use ff_ui_win32::util::{from_wide, to_wide, to_wide_null};
use windows::Win32::Foundation::{FILETIME, SYSTEMTIME};
use windows::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_HIDDEN, GetFileAttributesW, INVALID_FILE_ATTRIBUTES,
};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::UI::Shell::{KF_FLAG_DONT_VERIFY, SHGetKnownFolderPath};
use windows_core::{GUID, PCWSTR};

#[link(name = "kernel32")]
unsafe extern "system" {
    fn FileTimeToSystemTime(lpfiletime: *const FILETIME, lpsystemtime: *mut SYSTEMTIME) -> i32;
    fn SystemTimeToTzSpecificLocalTime(
        lptimezoneinformation: *const core::ffi::c_void,
        lpuniversaltime: *const SYSTEMTIME,
        lplocaltime: *mut SYSTEMTIME,
    ) -> i32;
}

#[link(name = "advapi32")]
unsafe extern "system" {
    fn RegGetValueW(
        hkey: isize,
        lpsubkey: *const u16,
        lpvalue: *const u16,
        dwflags: u32,
        pdwtype: *mut u32,
        pvdata: *mut core::ffi::c_void,
        pcbdata: *mut u32,
    ) -> i32;
}

#[must_use]
pub fn system_prefers_dark_mode() -> bool {
    const HKEY_CURRENT_USER: isize = -0x7FFF_FFFFi32 as isize;
    const RRF_RT_REG_DWORD: u32 = 0x0000_0010;
    let subkey = to_wide_null(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize");
    let value = to_wide_null("AppsUseLightTheme");
    let mut light: u32 = 0;
    let mut size: u32 = std::mem::size_of::<u32>() as u32;
    // SAFETY: Stack `light` matches `size` (`u32`) for `RegGetValueW`.
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            subkey.as_ptr(),
            value.as_ptr(),
            RRF_RT_REG_DWORD,
            core::ptr::null_mut(),
            (&raw mut light).cast(),
            &raw mut size,
        )
    };
    if status == 0 { light == 0 } else { true }
}

#[must_use]
pub const fn offset_rect(
    rect: ff_ui_core::ui_theme::RectF,
    dx: f32,
    dy: f32,
) -> ff_ui_core::ui_theme::RectF {
    ff_ui_core::ui_theme::RectF::new(
        rect.left + dx,
        rect.top + dy,
        rect.right + dx,
        rect.bottom + dy,
    )
}

#[must_use]
pub fn resolve_effective_theme(
    base: &ff_ui_core::ui_theme::UiTheme,
) -> ff_ui_core::ui_theme::UiTheme {
    if !ff_ui_win32::ui_style::system_high_contrast() {
        return *base;
    }
    let mut hc = *base;
    let win_bg = ff_ui_win32::ui_style::from_d2d_color(ff_ui_win32::ui_style::sys_color_d2d(
        windows::Win32::Graphics::Gdi::COLOR_WINDOW,
    ));
    let win_text = ff_ui_win32::ui_style::from_d2d_color(ff_ui_win32::ui_style::sys_color_d2d(
        windows::Win32::Graphics::Gdi::COLOR_WINDOWTEXT,
    ));
    let hi_bg = ff_ui_win32::ui_style::from_d2d_color(ff_ui_win32::ui_style::sys_color_d2d(
        windows::Win32::Graphics::Gdi::COLOR_HIGHLIGHT,
    ));
    let hi_text = ff_ui_win32::ui_style::from_d2d_color(ff_ui_win32::ui_style::sys_color_d2d(
        windows::Win32::Graphics::Gdi::COLOR_HIGHLIGHTTEXT,
    ));
    let gray_text = ff_ui_win32::ui_style::from_d2d_color(ff_ui_win32::ui_style::sys_color_d2d(
        windows::Win32::Graphics::Gdi::COLOR_GRAYTEXT,
    ));
    hc.background = win_bg;
    hc.surface = win_bg;
    hc.surface_elevated = win_bg;
    hc.surface_subtle = win_bg;
    hc.content_layer = win_bg;
    hc.content_layer_opaque = win_bg;
    hc.card_fill = win_bg;
    hc.card_stroke = win_text;
    hc.control_fill = win_bg;
    hc.control_hover = hi_bg;
    hc.control_press = hi_bg;
    hc.control_stroke = win_text;
    hc.border = win_text;
    hc.divider_subtle = win_text;
    hc.text = win_text;
    hc.text_secondary = win_text;
    hc.text_tertiary = gray_text;
    hc.text_disabled = gray_text;
    hc.text_on_accent = hi_text;
    hc.accent = hi_bg;
    hc.accent_hover = hi_bg;
    hc.selection_fill = hi_bg;
    hc.selection_stroke = hi_text;
    hc.focus_stroke = hi_text;
    hc.hover_overlay = hi_bg;
    hc.press_overlay = hi_bg;
    hc.folder_glyph = hi_bg;
    hc.file_glyph = win_text;
    hc.drive_bar_normal = hi_bg;
    hc.drive_bar_caution = hi_bg;
    hc.drive_bar_critical = hi_bg;
    hc
}

pub const UIA_CONTROL_BUTTON: i32 = 50000;
pub const UIA_CONTROL_EDIT: i32 = 50004;
pub const UIA_CONTROL_LIST: i32 = 50008;
pub const UIA_CONTROL_LIST_ITEM: i32 = 50007;
pub const UIA_CONTROL_PANE: i32 = 50033;
pub const UIA_CONTROL_TAB_ITEM: i32 = 50019;
pub const UIA_CONTROL_TEXT: i32 = 50020;
pub const UIA_CONTROL_TOOLBAR: i32 = 50021;
pub const UIA_CONTROL_TREE: i32 = 50023;
pub const UIA_CONTROL_TREE_ITEM: i32 = 50024;
pub const UIA_CONTROL_GROUP: i32 = 50026;

#[derive(Debug, Clone, Default)]
pub struct UiaSurfaceNodeDesc {
    pub key: String,
    pub parent_key: String,
    pub name: String,
    pub automation_id: String,
    pub value: String,
    pub control_type: i32,
    pub bounds_dip: ff_ui_core::ui_theme::RectF,
    pub selected: bool,
    pub expanded: bool,
    pub has_expand_collapse: bool,
}

impl UiaSurfaceNodeDesc {
    #[must_use]
    pub fn new(
        key: impl Into<String>,
        name: impl Into<String>,
        control_type: i32,
        bounds_dip: ff_ui_core::ui_theme::RectF,
    ) -> Self {
        Self {
            key: key.into(),
            parent_key: String::new(),
            name: name.into(),
            automation_id: String::new(),
            value: String::new(),
            control_type,
            bounds_dip,
            selected: false,
            expanded: false,
            has_expand_collapse: false,
        }
    }
}

pub const K_GLYPH_HOME: &str = "\u{E80F}";
pub const K_GLYPH_GALLERY: &str = "\u{EB9F}";
pub const K_GLYPH_THIS_PC: &str = "\u{E7F4}";
pub const K_GLYPH_FOLDER: &str = "\u{E8B7}";
pub const K_GLYPH_FILE: &str = "\u{E8A5}";
pub const K_GLYPH_STORAGE: &str = "\u{E9D9}";

#[must_use]
pub fn join_path(folder: &str, name: &str) -> String {
    if folder.is_empty() {
        return name.to_owned();
    }
    if name.is_empty() {
        return folder.to_owned();
    }
    if folder.ends_with('\\') || folder.ends_with('/') {
        format!("{folder}{name}")
    } else {
        format!("{folder}\\{name}")
    }
}

#[must_use]
pub fn normalize_folder_path(raw: &str) -> String {
    if raw.is_empty() {
        return String::new();
    }
    let replaced = raw.replace('/', "\\");
    let mut path = strip_display_path_prefix(&replaced);
    let b = path.as_bytes();
    if b.len() == 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
        path.push('\\');
        return path;
    }
    while path.len() > 3 && path.ends_with('\\') {
        path.pop();
    }
    path
}

#[must_use]
pub fn parent_directory_of(path: &str) -> String {
    if path.is_empty() {
        return String::new();
    }
    let norm = normalize_folder_path(path);
    let b = norm.as_bytes();
    if norm.len() <= 3 && b.len() >= 2 && b[1] == b':' {
        return String::new();
    }
    let Some(sep) = norm.rfind('\\') else {
        return String::new();
    };
    if sep == 2 && b.get(1) == Some(&b':') {
        return norm[..3].to_owned();
    }
    if sep == 0 {
        return String::new();
    }
    norm[..sep].to_owned()
}

#[must_use]
pub fn file_name_of(path: &str) -> String {
    if path.is_empty() {
        return String::new();
    }
    let norm = normalize_folder_path(path);
    let b = norm.as_bytes();
    if norm.len() <= 3 && b.len() >= 2 && b[1] == b':' {
        return norm;
    }
    match norm.rfind('\\') {
        Some(sep) if sep + 1 < norm.len() => norm[sep + 1..].to_owned(),
        _ => norm,
    }
}

#[must_use]
pub fn extract_extension_lower(name: &str) -> String {
    let Some(dot) = name.rfind('.') else {
        return String::new();
    };
    if dot == 0 || dot + 1 >= name.len() {
        return String::new();
    }
    name[dot..].to_lowercase()
}

#[must_use]
pub fn format_display_name(
    raw_name: &str,
    is_directory: bool,
    ext_lower: &str,
    show_extensions: bool,
) -> String {
    if show_extensions || is_directory || ext_lower.is_empty() {
        return raw_name.to_owned();
    }
    if raw_name.len() > ext_lower.len() {
        raw_name[..raw_name.len() - ext_lower.len()].to_owned()
    } else {
        raw_name.to_owned()
    }
}

#[must_use]
pub fn describe_type_label(is_directory: bool, ext_lower: &str) -> String {
    if is_directory {
        return "File folder".to_owned();
    }
    if ext_lower.is_empty() {
        return "File".to_owned();
    }
    match ext_lower {
        ".txt" => "Text Document".to_owned(),
        ".md" => "Markdown Document".to_owned(),
        ".pdf" => "PDF Document".to_owned(),
        ".doc" | ".docx" => "Word Document".to_owned(),
        ".xls" | ".xlsx" => "Excel Worksheet".to_owned(),
        ".ppt" | ".pptx" => "PowerPoint Presentation".to_owned(),
        ".png" => "PNG Image".to_owned(),
        ".jpg" | ".jpeg" => "JPEG Image".to_owned(),
        ".webp" => "WebP Image".to_owned(),
        ".gif" => "GIF Image".to_owned(),
        ".svg" => "SVG Image".to_owned(),
        ".mp4" | ".mkv" | ".mov" | ".avi" => "Video File".to_owned(),
        ".mp3" | ".wav" | ".flac" | ".ogg" => "Audio File".to_owned(),
        ".zip" => "Compressed (zipped) Folder".to_owned(),
        ".7z" | ".rar" | ".tar" | ".gz" => "Archive File".to_owned(),
        ".exe" => "Application".to_owned(),
        ".dll" => "Application extension".to_owned(),
        ".lnk" => "Shortcut".to_owned(),
        ".json" => "JSON File".to_owned(),
        ".xml" => "XML File".to_owned(),
        ".html" | ".htm" => "HTML Document".to_owned(),
        ".rs" => "Rust Source".to_owned(),
        ".toml" => "TOML Document".to_owned(),
        ".cpp" | ".cc" | ".cxx" => "C++ Source".to_owned(),
        ".h" | ".hpp" => "C/C++ Header".to_owned(),
        ".py" => "Python Source".to_owned(),
        ".js" | ".ts" => "Script File".to_owned(),
        ".ps1" => "Windows PowerShell Script".to_owned(),
        ".bat" | ".cmd" => "Windows Batch File".to_owned(),
        other => format!(
            "{} File",
            other.trim_start_matches('.').to_ascii_uppercase()
        ),
    }
}

#[must_use]
pub fn format_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut val = bytes as f64;
    let mut unit = 0usize;
    while val >= 1024.0 && unit + 1 < UNITS.len() {
        val /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else if val >= 100.0 {
        format!("{val:.0} {}", UNITS[unit])
    } else if val >= 10.0 {
        format!("{val:.1} {}", UNITS[unit])
    } else {
        format!("{val:.2} {}", UNITS[unit])
    }
}

#[must_use]
pub fn format_with_commas(value: u64) -> String {
    let digits = value.to_string();
    if digits.len() <= 3 {
        return digits;
    }
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    let first = digits.len() % 3;
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && i >= first && (i - first).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

#[must_use]
pub fn format_filetime(ft64: u64) -> String {
    if ft64 == 0 {
        return String::new();
    }
    let ft = FILETIME {
        dwLowDateTime: (ft64 & 0xFFFF_FFFF) as u32,
        dwHighDateTime: ((ft64 >> 32) & 0xFFFF_FFFF) as u32,
    };
    let mut utc = SYSTEMTIME::default();
    // SAFETY: `ft` and `utc` are valid stack structs.
    if unsafe { FileTimeToSystemTime(&ft, &mut utc) } == 0 {
        return String::new();
    }
    let mut local = SYSTEMTIME::default();
    // SAFETY: Converts UTC `SYSTEMTIME` to local timezone.
    if unsafe { SystemTimeToTzSpecificLocalTime(core::ptr::null(), &utc, &mut local) } == 0 {
        local = utc;
    }
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}",
        local.wYear, local.wMonth, local.wDay, local.wHour, local.wMinute
    )
}

#[must_use]
pub fn path_exists_on_disk(path: &str) -> bool {
    if path.is_empty() {
        return false;
    }
    let wide = extended_length_path_wide(path);
    // SAFETY: `wide` is NUL-terminated UTF-16.
    unsafe { GetFileAttributesW(PCWSTR(wide.as_ptr())) != INVALID_FILE_ATTRIBUTES }
}

#[must_use]
pub fn is_directory_on_disk(path: &str) -> bool {
    if path.is_empty() {
        return false;
    }
    let wide = extended_length_path_wide(path);
    // SAFETY: `wide` is NUL-terminated UTF-16.
    let attrs = unsafe { GetFileAttributesW(PCWSTR(wide.as_ptr())) };
    attrs != INVALID_FILE_ATTRIBUTES && (attrs & FILE_ATTRIBUTE_DIRECTORY.0) != 0
}

/// Resolves a Windows known folder using `KF_FLAG_DONT_VERIFY` so redirected cloud
/// folders never trigger hydration.
#[must_use]
pub fn get_known_folder_path_safe(folder_id: &GUID) -> String {
    // SAFETY: `SHGetKnownFolderPath` allocates a `PWSTR` freed via `CoTaskMemFree`.
    let Ok(raw) = (unsafe { SHGetKnownFolderPath(folder_id, KF_FLAG_DONT_VERIFY, None) }) else {
        return String::new();
    };
    if raw.0.is_null() {
        return String::new();
    }
    // SAFETY: `raw` is a NUL-terminated string allocated by `SHGetKnownFolderPath`.
    let slice = unsafe { raw.as_wide() };
    let path = normalize_folder_path(&from_wide(slice));
    // SAFETY: `raw.0` was allocated by `SHGetKnownFolderPath`.
    unsafe {
        CoTaskMemFree(Some(raw.0.cast()));
    }
    path
}

#[must_use]
pub fn default_system_drive_root() -> String {
    if let Ok(sys_drive) = std::env::var("SystemDrive")
        && sys_drive.len() >= 2
        && sys_drive.as_bytes()[1] == b':'
    {
        return format!(
            "{}:\\",
            (sys_drive.as_bytes()[0] as char).to_ascii_uppercase()
        );
    }
    r"C:\".to_owned()
}

#[must_use]
pub fn snapshot_entry_to_explorer_item(
    folder_path: &str,
    entry: &ff_protocol::snapshot_format::SnapshotDirectoryEntry,
    show_extensions: bool,
) -> ExplorerFileItem {
    let raw_name = from_wide(&entry.name);
    let ext_lower = if entry.is_directory {
        String::new()
    } else {
        extract_extension_lower(&raw_name)
    };
    ExplorerFileItem {
        name: format_display_name(&raw_name, entry.is_directory, &ext_lower, show_extensions),
        full_path: join_path(folder_path, &raw_name),
        parent_path: folder_path.to_owned(),
        extension: ext_lower.clone(),
        type_label: describe_type_label(entry.is_directory, &ext_lower),
        size_bytes: entry.size_bytes,
        allocated_size_bytes: entry.allocated_size_bytes,
        allocated_size_known: entry.allocated_size_known,
        modified_time: entry.last_modified_time,
        created_time: entry.creation_time,
        attributes: entry.attributes,
        is_directory: entry.is_directory,
        is_cloud_placeholder: ff_ui_core::preview_model::is_cloud_placeholder_attributes(
            entry.attributes,
        ),
        is_hidden: (entry.attributes & FILE_ATTRIBUTE_HIDDEN.0) != 0,
        persistent_indexed: entry.volume_row_id != 0,
        volume_row_id: entry.volume_row_id,
        frn: entry.file_id_low,
        parent_frn: entry.parent_id_low,
        folder_size_known: false,
        folder_size_bytes: 0,
        folder_item_count: 0,
        match_tier: SearchMatchTier::Substring,
    }
}

#[must_use]
pub fn compare_natural_wide(left: &str, right: &str) -> std::cmp::Ordering {
    #[link(name = "shlwapi")]
    unsafe extern "system" {
        fn StrCmpLogicalW(psz1: *const u16, psz2: *const u16) -> i32;
    }
    let w1 = to_wide_null(left);
    let w2 = to_wide_null(right);
    // SAFETY: `w1` and `w2` are NUL-terminated UTF-16 buffers.
    let cmp = unsafe { StrCmpLogicalW(w1.as_ptr(), w2.as_ptr()) };
    cmp.cmp(&0)
}

#[must_use]
pub fn compare_ordinal_ignore_case(left: &str, right: &str) -> std::cmp::Ordering {
    let w1 = to_wide(left);
    let w2 = to_wide(right);
    ff_search::needle::compare_ordinal_u16(&w1, &w2)
}

#[must_use]
pub fn is_thumbnail_eligible_extension(ext_lower: &str) -> bool {
    matches!(
        ext_lower.to_ascii_lowercase().as_str(),
        ".png"
            | ".jpg"
            | ".jpeg"
            | ".gif"
            | ".bmp"
            | ".webp"
            | ".ico"
            | ".tif"
            | ".tiff"
            | ".heic"
            | ".avif"
            | ".svg"
            | ".jfif"
            | ".mp4"
            | ".mkv"
            | ".mov"
            | ".avi"
            | ".wmv"
            | ".webm"
            | ".m4v"
            | ".pdf"
    )
}
