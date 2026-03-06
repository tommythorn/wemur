//! Neon Plasma — bare-metal RV32IMC demo
//!
//! RGB 5:6:5 HiColor framebuffer at 640×480 (each pixel is one u16).
//! Move the crosshair with WASD or arrow keys.
//! Any other key flips the color phase for one frame.

#![no_std]
#![no_main]

use core::arch::global_asm;
use core::panic::PanicInfo;

// ── Entry stub ────────────────────────────────────────────────────────────────
global_asm!(
    ".section .text._start, \"ax\"",
    ".global _start",
    "_start:",
    "   li   sp, 0x20200000",   // stack top (below framebuffer)
    "   call plasma_main",
    "   j    .",                // halt if plasma_main ever returns
);

// ── Memory map ────────────────────────────────────────────────────────────────

const VID_BASE_REG:  u32 = 0x1000_0008; // write: set pixel data address
const VID_FRAME_REG: u32 = 0x1000_0010; // read:  free-running vsync counter
const UART_TX_REG:   u32 = 0x1010_0000; // write: transmit byte
const UART_RX_REG:   u32 = 0x1010_0004; // read:  bit31=empty, bits[7:0]=char

const FB_ADDR: u32 = 0x2020_0000;
const W: usize     = 640;
const H: usize     = 480;

// ── MMIO primitives ───────────────────────────────────────────────────────────

#[inline(always)]
unsafe fn rd32(a: u32) -> u32 { (a as *const u32).read_volatile() }
#[inline(always)]
unsafe fn wr32(a: u32, v: u32) { (a as *mut u32).write_volatile(v) }

fn uart_getc() -> Option<u8> {
    let v = unsafe { rd32(UART_RX_REG) };
    if v >> 31 != 0 { None } else { Some(v as u8) }
}

fn uart_puts(s: &[u8]) {
    for &c in s { unsafe { wr32(UART_TX_REG, c as u32) } }
}

fn uart_u32(mut v: u32) {
    if v == 0 { unsafe { wr32(UART_TX_REG, b'0' as u32) }; return; }
    let mut buf = [0u8; 10];
    let mut i = 10usize;
    while v > 0 {
        i -= 1;
        buf[i] = b'0' + (v % 10) as u8;
        v /= 10;
    }
    uart_puts(&buf[i..]);
}

// ── Sin table: sin(2π·i/256) × 127 ───────────────────────────────────────────

static SIN8: [i8; 256] = [
       0,   3,   6,   9,  12,  16,  19,  22,  25,  28,  31,  34,  37,  40,  43,  46,
      49,  51,  54,  57,  60,  63,  65,  68,  71,  73,  76,  78,  81,  83,  85,  88,
      90,  92,  94,  96,  98, 100, 102, 104, 106, 107, 109, 111, 112, 113, 115, 116,
     117, 118, 120, 121, 122, 122, 123, 124, 125, 125, 126, 126, 126, 127, 127, 127,
     127, 127, 127, 127, 126, 126, 126, 125, 125, 124, 123, 122, 122, 121, 120, 118,
     117, 116, 115, 113, 112, 111, 109, 107, 106, 104, 102, 100,  98,  96,  94,  92,
      90,  88,  85,  83,  81,  78,  76,  73,  71,  68,  65,  63,  60,  57,  54,  51,
      49,  46,  43,  40,  37,  34,  31,  28,  25,  22,  19,  16,  12,   9,   6,   3,
       0,  -3,  -6,  -9, -12, -16, -19, -22, -25, -28, -31, -34, -37, -40, -43, -46,
     -49, -51, -54, -57, -60, -63, -65, -68, -71, -73, -76, -78, -81, -83, -85, -88,
     -90, -92, -94, -96, -98,-100,-102,-104,-106,-107,-109,-111,-112,-113,-115,-116,
    -117,-118,-120,-121,-122,-122,-123,-124,-125,-125,-126,-126,-126,-127,-127,-127,
    -127,-127,-127,-127,-126,-126,-126,-125,-125,-124,-123,-122,-122,-121,-120,-118,
    -117,-116,-115,-113,-112,-111,-109,-107,-106,-104,-102,-100, -98, -96, -94, -92,
     -90, -88, -85, -83, -81, -78, -76, -73, -71, -68, -65, -63, -60, -57, -54, -51,
     -49, -46, -43, -40, -37, -34, -31, -28, -25, -22, -19, -16, -12,  -9,  -6,  -3,
];

#[inline(always)]
fn s8(phase: u8) -> i16 { SIN8[phase as usize] as i16 }

// ── RGB565 pixel encoding ─────────────────────────────────────────────────────
//
// Packs 8-bit R, G, B components into a single 16-bit word:
//   bits [15:11] = R (5 bits, top 5 of the 8-bit value)
//   bits [10: 5] = G (6 bits, top 6 of the 8-bit value)
//   bits [ 4: 0] = B (5 bits, top 5 of the 8-bit value)

#[inline(always)]
fn rgb565(r: u8, g: u8, b: u8) -> u16 {
    ((r as u16 >> 3) << 11) | ((g as u16 >> 2) << 5) | (b as u16 >> 3)
}

// Write a single pixel.
#[inline(always)]
unsafe fn write_px(row: usize, col: usize, px: u16) {
    let addr = (FB_ADDR as usize) + (row * W + col) * 2;
    (addr as *mut u16).write_volatile(px);
}

// ── Plasma ────────────────────────────────────────────────────────────────────

fn render_plasma(t: u8, cx: i32, cy: i32, phase_flip: bool) {
    let hue_offset: u8 = if phase_flip { 128 } else { 0 };

    for r in 0..H {
        for c in 0..W {
            let xp = (c >> 2) as u8;
            let yp = (r >> 2) as u8;

            // Three sin waves with different phases produce smooth color bands.
            let a  = s8(xp.wrapping_add(t));
            let b  = s8(yp.wrapping_add(t).wrapping_add(85));
            let cc = s8(xp.wrapping_add(yp).wrapping_add(t.wrapping_mul(2)));

            // Ripple radiating outward from the cursor (Manhattan distance).
            let dx   = (c as i32 - cx).unsigned_abs().min(255) as u8;
            let dy   = (r as i32 - cy).unsigned_abs().min(255) as u8;
            let dist = dx.saturating_add(dy);
            let rip  = s8(dist.wrapping_sub(t.wrapping_mul(3))) >> 1;

            let sum = a + b + cc + rip;  // ≈ −380..380

            // Map to a hue angle [0..255].
            let hue = ((sum.clamp(-380, 380) + 380) as u32 * 255 / 760) as u8;
            let hue = hue.wrapping_add(hue_offset);

            // Convert hue to RGB via a six-sector color wheel.
            // Each sector spans 256/6 ≈ 43 steps.
            let sector = (hue as u16 * 6) >> 8;          // 0..5
            let frac   = ((hue as u16 * 6) & 0xFF) as u8; // 0..255 within sector

            // Luma: a slower independent wave modulates brightness.
            let yph = xp.wrapping_sub(yp).wrapping_add(t);
            // Brightness in [128..255] to keep colors vivid.
            let bright = (128 + ((s8(yph) + 127) >> 1)) as u8;

            let (r8, g8, b8) = hue_to_rgb(sector as u8, frac, bright);

            unsafe { write_px(r, c, rgb565(r8, g8, b8)); }
        }
    }
}

/// Six-sector HSV→RGB with fixed saturation=1 and caller-supplied value.
/// `sector` ∈ 0..5, `frac` ∈ 0..255, `val` ∈ 0..255.
#[inline(always)]
fn hue_to_rgb(sector: u8, frac: u8, val: u8) -> (u8, u8, u8) {
    // p = val * (1 - sat) = 0  (sat fixed at 1)
    // q = val * (1 - frac)     ascending-complement
    // t_v = val * frac         descending-complement  (t renamed to avoid clash)
    let q  = ((val as u16 * (255 - frac as u16)) >> 8) as u8;
    let tv = ((val as u16 * frac as u16)          >> 8) as u8;
    match sector {
        0 => (val, tv,  0  ),
        1 => (q,   val, 0  ),
        2 => (0,   val, tv ),
        3 => (0,   q,   val),
        4 => (tv,  0,   val),
        _ => (val, 0,   q  ),
    }
}

// ── Crosshair ─────────────────────────────────────────────────────────────────

fn draw_crosshair(cx: i32, cy: i32) {
    const ARM: i32  = 20;
    const GAP: i32  = 4;
    // Bright white in RGB565.
    const WHITE: u16 = 0xFFFF;

    let arm = |sign: i32| {
        for d in GAP..=ARM {
            let d = sign * d;
            let hx = cx + d;
            if hx >= 0 && hx < W as i32 && cy >= 0 && cy < H as i32 {
                unsafe { write_px(cy as usize, hx as usize, WHITE); }
            }
            let vy = cy + d;
            if vy >= 0 && vy < H as i32 && cx >= 0 && cx < W as i32 {
                unsafe { write_px(vy as usize, cx as usize, WHITE); }
            }
        }
        // 3-pixel-wide serif tick at the tip.
        let tip = sign * ARM;
        for t in -1i32..=1 {
            let hx = cx + tip; let ry = cy + t;
            if hx >= 0 && hx < W as i32 && ry >= 0 && ry < H as i32 {
                unsafe { write_px(ry as usize, hx as usize, WHITE); }
            }
            let vy = cy + tip; let rx = cx + t;
            if vy >= 0 && vy < H as i32 && rx >= 0 && rx < W as i32 {
                unsafe { write_px(vy as usize, rx as usize, WHITE); }
            }
        }
    };
    arm(1);
    arm(-1);
}

// ── Input ─────────────────────────────────────────────────────────────────────

#[derive(Copy, Clone, PartialEq)]
enum Esc { None, Got1b, GotBracket }

struct Input {
    esc:   Esc,
    dx:    i32,
    dy:    i32,
    flash: bool,
}

impl Input {
    const fn new() -> Self { Self { esc: Esc::None, dx: 0, dy: 0, flash: false } }

    fn pump(&mut self) {
        while let Some(b) = uart_getc() {
            match self.esc {
                Esc::None => match b {
                    b'w' | b'k' => self.dy -= 1,
                    b's' | b'j' => self.dy += 1,
                    b'a' | b'h' => self.dx -= 1,
                    b'd' | b'l' => self.dx += 1,
                    0x1b        => self.esc = Esc::Got1b,
                    _           => self.flash = true,
                },
                Esc::Got1b => {
                    self.esc = if b == b'[' { Esc::GotBracket } else { Esc::None };
                }
                Esc::GotBracket => {
                    match b {
                        b'A' => self.dy -= 1,
                        b'B' => self.dy += 1,
                        b'C' => self.dx += 1,
                        b'D' => self.dx -= 1,
                        _    => {}
                    }
                    self.esc = Esc::None;
                }
            }
        }
    }
}

// ── Entry point ───────────────────────────────────────────────────────────────

#[no_mangle]
pub extern "C" fn plasma_main() -> ! {
    uart_puts(b"\r\n[plasma] _start reached\r\n");

    unsafe { wr32(VID_BASE_REG, FB_ADDR); }

    uart_puts(b"[plasma] VID_BASE set, entering loop\r\n");

    let mut cx: i32         = (W / 2) as i32;
    let mut cy: i32         = (H / 2) as i32;
    let mut t:  u8          = 0;
    let mut last_frame: u32 = 0;
    let mut input           = Input::new();
    let mut debug_countdown = 0u32;
    const  SPEED: i32       = 6;

    loop {
        input.pump();

        let vf = unsafe { rd32(VID_FRAME_REG) };
        if vf == last_frame { continue; }
        last_frame = vf;

        debug_countdown += 1;
        if debug_countdown >= 90 {
            uart_puts(b"[plasma] frame ");
            uart_u32(last_frame);
            uart_puts(b"\r\n");
            debug_countdown = 0;
        }

        cx = (cx + input.dx * SPEED).clamp(0, W as i32 - 1);
        cy = (cy + input.dy * SPEED).clamp(0, H as i32 - 1);
        let flash   = input.flash;
        input.dx    = 0;
        input.dy    = 0;
        input.flash = false;

        render_plasma(t, cx, cy, flash);
        draw_crosshair(cx, cy);

        t = t.wrapping_add(1);
    }
}

#[panic_handler]
fn panic(_: &PanicInfo) -> ! {
    uart_puts(b"\r\n*** PANIC ***\r\n");
    loop {}
}
