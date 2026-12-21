//! Lightweight Windows cursor shape reader using raw user32 FFI
//! (no extra crate dependencies).

#[cfg(target_os = "windows")]
mod imp {
    use std::sync::OnceLock;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct POINT {
        x: i32,
        y: i32,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct CURSORINFO {
        cb_size: u32,
        flags: u32,
        h_cursor: isize,
        pt_screen_pos: POINT,
    }

    const CURSOR_SHOWING: u32 = 0x0000_0001;

    #[link(name = "user32")]
    extern "system" {
        fn GetCursorInfo(pci: *mut CURSORINFO) -> i32;
        fn LoadCursorW(hinstance: isize, lpcursorname: *const u16) -> isize;
    }

    const STANDARD_CURSORS: &[(usize, &str)] = &[
        (32512, "default"),     // IDC_ARROW
        (32513, "text"),        // IDC_IBEAM
        (32514, "wait"),        // IDC_WAIT
        (32515, "crosshair"),   // IDC_CROSS
        (32642, "nwse-resize"), // IDC_SIZENWSE
        (32643, "nesw-resize"), // IDC_SIZENESW
        (32644, "ew-resize"),   // IDC_SIZEWE
        (32645, "ns-resize"),   // IDC_SIZENS
        (32646, "move"),        // IDC_SIZEALL
        (32648, "not-allowed"), // IDC_NO
        (32649, "pointer"),     // IDC_HAND
        (32650, "progress"),    // IDC_APPSTARTING
        (32651, "help"),        // IDC_HELP
    ];

    fn cursor_table() -> &'static [(isize, &'static str)] {
        static TABLE: OnceLock<Vec<(isize, &'static str)>> = OnceLock::new();
        TABLE.get_or_init(|| {
            let mut v = Vec::with_capacity(STANDARD_CURSORS.len());
            for &(id, css) in STANDARD_CURSORS {
                let h = unsafe { LoadCursorW(0, id as *const u16) };
                if h != 0 {
                    v.push((h, css));
                }
            }
            v
        })
    }

    pub fn current_cursor_shape() -> &'static str {
        let mut ci = CURSORINFO {
            cb_size: std::mem::size_of::<CURSORINFO>() as u32,
            flags: 0,
            h_cursor: 0,
            pt_screen_pos: POINT { x: 0, y: 0 },
        };
        if unsafe { GetCursorInfo(&mut ci) } == 0 {
            return "default";
        }
        if ci.flags & CURSOR_SHOWING == 0 || ci.h_cursor == 0 {
            return "default";
        }
        for &(h, css) in cursor_table() {
            if ci.h_cursor == h {
                return css;
            }
        }
        "default"
    }
}

#[cfg(target_os = "windows")]
pub use imp::current_cursor_shape;

/// Map macOS bridge cursor shape IDs to CSS cursor names.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn cursor_shape_from_id(id: i32) -> &'static str {
    match id {
        1 => "text",
        2 => "pointer",
        3 => "crosshair",
        4 => "ew-resize",
        5 => "ns-resize",
        6 => "nwse-resize",
        7 => "nesw-resize",
        8 => "not-allowed",
        9 => "grab",
        10 => "grabbing",
        11 => "copy",
        12 => "wait",
        13 => "col-resize",
        14 => "row-resize",
        15 => "zoom-in",
        16 => "zoom-out",
        17 => "vertical-text",
        18 => "context-menu",
        19 => "alias",
        _ => "default",
    }
}

#[cfg(target_os = "macos")]
pub fn current_cursor_shape() -> &'static str {
    extern "C" {
        fn mac_current_cursor_shape_id() -> i32;
    }
    cursor_shape_from_id(unsafe { mac_current_cursor_shape_id() })
}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
#[allow(dead_code)]
pub fn current_cursor_shape() -> &'static str {
    "default"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursor_shape_id_mapping_covers_common_shapes() {
        assert_eq!(cursor_shape_from_id(0), "default");
        assert_eq!(cursor_shape_from_id(1), "text");
        assert_eq!(cursor_shape_from_id(2), "pointer");
        assert_eq!(cursor_shape_from_id(3), "crosshair");
        assert_eq!(cursor_shape_from_id(4), "ew-resize");
        assert_eq!(cursor_shape_from_id(5), "ns-resize");
        assert_eq!(cursor_shape_from_id(6), "nwse-resize");
        assert_eq!(cursor_shape_from_id(7), "nesw-resize");
        assert_eq!(cursor_shape_from_id(8), "not-allowed");
        assert_eq!(cursor_shape_from_id(9), "grab");
        assert_eq!(cursor_shape_from_id(999), "default");
    }
}
