// SPDX-License-Identifier: Apache-2.0
// Original Kitab cursor artwork. Appended to Windows util.rs by patch_gpui.py.
// Windows has no system grab/grabbing cursors; retain its pointer for links.

fn kitab_hand_cursor(closed: bool) -> Option<HCURSOR> {
    static OPEN: OnceLock<Option<SafeCursor>> = OnceLock::new();
    static CLOSED: OnceLock<Option<SafeCursor>> = OnceLock::new();
    const OPEN_PIXELS: &[&str] = &[
        "........................",
        "..........XX............",
        ".........XXXX...........",
        ".........XXXX..XX.......",
        ".....XX..XXXX.XXXX......",
        "....XXXX.XXXX.XXXX.XX...",
        "....XXXX.XXXX.XXXX.XXX..",
        "....XXXX.XXXXXXXXXXXXX..",
        "....XXXXXXXXXXXXXXXXX..",
        "....XXXXXXXXXXXXXXXXX..",
        ".....XXXXXXXXXXXXXXXX..",
        ".XX..XXXXXXXXXXXXXXXX..",
        "XXXX.XXXXXXXXXXXXXXXX..",
        "XXXXXXXXXXXXXXXXXXXX...",
        ".XXXXXXXXXXXXXXXXXXX...",
        "..XXXXXXXXXXXXXXXXXX...",
        "...XXXXXXXXXXXXXXXXX...",
        "....XXXXXXXXXXXXXXXX...",
        ".....XXXXXXXXXXXXXX....",
        "......XXXXXXXXXXXXX....",
        "......XXXXXXXXXXXXX....",
        "......XXXXXXXXXXXXX....",
        ".......XXXXXXXXXXX.....",
        "........................",
    ];
    const CLOSED_PIXELS: &[&str] = &[
        "........................",
        "........................",
        "........................",
        "........................",
        "........................",
        "........................",
        ".......XXX.XXX..........",
        "......XXXXXXXXXXX.......",
        ".....XXXXXXXXXXXXX......",
        "....XXXXXXXXXXXXXXX.....",
        "....XXXXXXXXXXXXXXX.....",
        "..XXXXXXXXXXXXXXXXX.....",
        ".XXXXXXXXXXXXXXXXXX.....",
        ".XXXXXXXXXXXXXXXXXX.....",
        "..XXXXXXXXXXXXXXXXX.....",
        "...XXXXXXXXXXXXXXXX.....",
        "....XXXXXXXXXXXXXX......",
        ".....XXXXXXXXXXXXX......",
        ".....XXXXXXXXXXXXX......",
        ".....XXXXXXXXXXXXX......",
        "......XXXXXXXXXXX.......",
        "........................",
        "........................",
        "........................",
    ];
    let cursor = (if closed { &CLOSED } else { &OPEN }).get_or_init(|| {
        let pixels = if closed { CLOSED_PIXELS } else { OPEN_PIXELS };
        // Honour the user's system cursor dimensions. Monochrome masks scale
        // together with the hotspot, and keep a black edge on white fill.
        let width = unsafe { GetSystemMetrics(SM_CXCURSOR) }.clamp(24, 256) as usize;
        let height = unsafe { GetSystemMetrics(SM_CYCURSOR) }.clamp(24, 256) as usize;
        let stride = width.div_ceil(16) * 2;
        let mut and_mask = vec![0xffu8; stride * height];
        let mut xor_mask = vec![0u8; stride * height];
        let filled = |x: isize, y: isize| {
            x >= 0
                && y >= 0
                && pixels
                    .get(y as usize)
                    .and_then(|row| row.as_bytes().get(x as usize))
                    == Some(&b'X')
        };
        for y in 0..height {
            for x in 0..width {
                let sx = (x * 24 / width) as isize;
                let sy = (y * 24 / height) as isize;
                if !filled(sx, sy) {
                    continue;
                }
                let byte = y * stride + x / 8;
                let bit = 0x80 >> (x % 8);
                and_mask[byte] &= !bit;
                if filled(sx - 1, sy)
                    && filled(sx + 1, sy)
                    && filled(sx, sy - 1)
                    && filled(sx, sy + 1)
                {
                    xor_mask[byte] |= bit;
                }
            }
        }
        // Two process-lifetime handles, cached once. No cursor files or DLLs.
        unsafe {
            CreateCursor(
                None,
                (width / 2) as i32,
                (height / 2) as i32,
                width as i32,
                height as i32,
                and_mask.as_ptr().cast(),
                xor_mask.as_ptr().cast(),
            )
        }
        .log_err()
        .map(Into::into)
    });
    cursor.as_ref().map(|cursor| **cursor)
}
