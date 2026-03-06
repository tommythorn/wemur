// Cargo.toml:
// [dependencies]
// wasm-bindgen = "0.2"
// wasm-bindgen-futures = "0.4"
// js-sys = "0.3"
// console_error_panic_hook = "0.1"
// [dependencies.web-sys]
// version = "0.3"
// features = [
//   "Document", "Element", "HtmlInputElement", "HtmlHeadElement",
//   "HtmlCanvasElement", "CanvasRenderingContext2d", "ImageData",
//   "Window", "Performance", "Event", "EventTarget",
//   "KeyboardEvent", "MouseEvent", "console",
//   "HtmlButtonElement", "HtmlAnchorElement",
//   "HtmlElement",
//   "TouchEvent", "TouchList", "Touch", "DomRect",
//   "Blob", "BlobPropertyBag", "Url",
//   "File", "FileList", "FileReader",
// ]

use js_sys::{self, Reflect};
use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;
use wasm_bindgen::JsCast;
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::{JsFuture, future_to_promise, spawn_local};
use web_sys::{
    Blob, BlobPropertyBag, CanvasRenderingContext2d, Document, FileReader, HtmlAnchorElement,
    HtmlButtonElement, HtmlCanvasElement, HtmlInputElement, ImageData, KeyboardEvent, Url,
};

const OPFS_FILENAME: &str = "state.riscv";

const RAM_BASE: u32 = 0x2000_0000; // 512 MiB — below this is framebuffer space
const RAM_SIZE: usize = 4 * 1024 * 1024;
const VID_BASE_ADDR: u32 = 0x1000_0000; // video control registers
const UART_BASE: u32 = 0x1010_0000;
const UART_RXDATA: u32 = 0x04;

// Default video geometry
const VID_DEFAULT_WIDTH: u32 = 640;
const VID_DEFAULT_HEIGHT: u32 = 480;
const VID_DEFAULT_BASE: u32 = RAM_BASE;

// ── UART ─────────────────────────────────────────────────────────────────────

struct Uart {
    rx_queue: VecDeque<u8>,
    tx_buffer: String,
}

impl Uart {
    fn new() -> Self {
        Self {
            rx_queue: VecDeque::new(),
            tx_buffer: String::new(),
        }
    }

    fn push_char(&mut self, c: char) {
        if c.is_ascii() {
            self.rx_queue.push_back(c as u8);
        }
    }

    fn read_rxdata(&mut self) -> u32 {
        match self.rx_queue.pop_front() {
            Some(b) => b as u32,
            None => 0x8000_0000,
        }
    }

    fn write_txdata(&mut self, value: u32) {
        let byte = (value & 0xFF) as u8;
        if byte == b'\n' {
            if !self.tx_buffer.is_empty() {
                web_sys::console::log_1(&format!("UART: {}", self.tx_buffer).into());
                self.tx_buffer.clear();
            }
        } else if byte == b'\\' || !byte.is_ascii() || byte.is_ascii_control() {
            self.tx_buffer.push_str(&format!("\\{:02x}", byte));
        } else {
            self.tx_buffer.push(byte as char);
        }
    }

    fn read_reg(&mut self, off: u32) -> u32 {
        if off == UART_RXDATA {
            self.read_rxdata()
        } else {
            0
        }
    }
    fn write_reg(&mut self, off: u32, v: u32) {
        if off == 0 {
            self.write_txdata(v);
        }
    }
}

// ── Video ─────────────────────────────────────────────────────────────────────
//
// Register map (all 32-bit, word-aligned at VID_BASE_ADDR):
//   0x00  WIDTH   r/w — shadow display width
//   0x04  HEIGHT  r/w — shadow display height
//   0x08  BASE    r/w — shadow RAM address of pixel 0
//   0x0C  OFFSET  r/w — shadow scroll offset (wraps within WIDTH×HEIGHT)
//   0x10  FRAME   r/o — free-running vsync counter; increments after each
//                       shadow→live latch, so changes exactly once per frame
//
// The CPU writes to the shadow registers.  At the start of every rendered
// frame the host latches shadow→live and then increments FRAME.  This gives
// a clean vsync primitive: spin until FRAME changes, then your new values
// are guaranteed to be live for the coming frame with no tearing.

struct VideoRegs {
    // live values — used by the renderer
    width: u32,
    height: u32,
    base: u32,
    offset: u32,
    frame: u32,
    // shadow values — written by the CPU
    sh_width: u32,
    sh_height: u32,
    sh_base: u32,
    sh_offset: u32,
}

impl VideoRegs {
    fn new() -> Self {
        Self {
            width: VID_DEFAULT_WIDTH,
            height: VID_DEFAULT_HEIGHT,
            base: VID_DEFAULT_BASE,
            offset: 0,
            frame: 0,
            sh_width: VID_DEFAULT_WIDTH,
            sh_height: VID_DEFAULT_HEIGHT,
            sh_base: VID_DEFAULT_BASE,
            sh_offset: 0,
        }
    }

    // Called by the renderer at the top of every frame.
    fn latch_and_tick(&mut self) {
        self.width = self.sh_width;
        self.height = self.sh_height;
        self.base = self.sh_base;
        let total = self.sh_width * self.sh_height;
        self.offset = if total > 0 { self.sh_offset % total } else { 0 };
        self.frame = self.frame.wrapping_add(1);
    }

    fn read_reg(&self, off: u32) -> u32 {
        match off {
            0x00 => self.sh_width,
            0x04 => self.sh_height,
            0x08 => self.sh_base,
            0x0C => self.sh_offset,
            0x10 => self.frame,
            _ => 255,
        }
    }

    fn write_reg(&mut self, off: u32, v: u32) {
        match off {
            0x00 => self.sh_width = v.max(1),
            0x04 => self.sh_height = v.max(1),
            0x08 => self.sh_base = v,
            0x0C => self.sh_offset = v,
            0x10 => {} // FRAME is read-only
            _ => {}
        }
    }
}

// ── CPU ───────────────────────────────────────────────────────────────────────

struct RiscVCpu {
    regs: [u32; 32],
    pc: u32,
    ram: Vec<u8>,
    /// Set whenever a store instruction executes.  Cleared by App::update after
    /// each frame so the renderer can skip re-drawing an unchanged framebuffer.
    dirty: bool,
    /// Set by WFI; cleared as soon as a UART byte arrives or a new frame fires.
    wfi_waiting: bool,
}

impl RiscVCpu {
    pub fn load_demo(&mut self) {
        let demo = include_bytes!("../plasma/plasma-demo.bin");
        self.ram[0..demo.len()].copy_from_slice(demo);
        self.pc = 0x2000_0000;
        self.regs[2] = 0x2020_0000; // Initial SP
    }

    fn new() -> Self {
        Self {
            regs: [0u32; 32],
            pc: RAM_BASE,
            ram: vec![0u8; RAM_SIZE],
            dirty: true, // force first render
            wfi_waiting: false,
        }
    }

    #[inline]
    fn ram_off(addr: u32) -> Option<usize> {
        if addr >= RAM_BASE && addr < RAM_BASE + RAM_SIZE as u32 {
            Some((addr - RAM_BASE) as usize)
        } else {
            None
        }
    }

    fn rb(&self, addr: u32, uart: &mut Uart, video: &mut VideoRegs) -> u8 {
        if (UART_BASE..UART_BASE + 0x10).contains(&addr) {
            return (uart.read_reg(addr - UART_BASE) & 0xFF) as u8;
        }
        if (VID_BASE_ADDR..VID_BASE_ADDR + 0x14).contains(&addr) {
            return (video.read_reg(addr - VID_BASE_ADDR) & 0xFF) as u8;
        }
        if let Some(o) = Self::ram_off(addr) {
            return self.ram[o];
        }
        0xEE
    }

    fn rw(&self, addr: u32, uart: &mut Uart, video: &mut VideoRegs) -> u32 {
        if (UART_BASE..UART_BASE + 0x10).contains(&addr) {
            return uart.read_reg(addr - UART_BASE);
        }
        if (VID_BASE_ADDR..VID_BASE_ADDR + 0x14).contains(&addr) {
            return video.read_reg(addr - VID_BASE_ADDR);
        }
        if let Some(o) = Self::ram_off(addr) {
            return if o + 3 <= RAM_SIZE {
                u32::from_le_bytes(self.ram[o..o + 4].try_into().unwrap())
            } else {
                0
            };
        }
        0
    }

    fn wb(&mut self, addr: u32, v: u8, uart: &mut Uart, video: &mut VideoRegs) {
        if (UART_BASE..UART_BASE + 0x10).contains(&addr) {
            uart.write_reg(addr - UART_BASE, v as u32);
            return;
        }
        if (VID_BASE_ADDR..VID_BASE_ADDR + 0x10).contains(&addr) {
            // byte writes to video regs do a read-modify-write on the 32-bit reg
            let off = addr - VID_BASE_ADDR;
            let shift = (off & 3) * 8;
            let old = video.read_reg(off & !3);
            let new = (old & !(0xFF << shift)) | ((v as u32) << shift);
            video.write_reg(off & !3, new);
            return;
        }
        if let Some(o) = Self::ram_off(addr) {
            self.ram[o] = v;
            self.dirty = true;
        }
    }

    fn ww(&mut self, addr: u32, v: u32, uart: &mut Uart, video: &mut VideoRegs) {
        if (UART_BASE..UART_BASE + 0x10).contains(&addr) {
            uart.write_reg(addr - UART_BASE, v);
            return;
        }
        if (VID_BASE_ADDR..VID_BASE_ADDR + 0x10).contains(&addr) {
            video.write_reg(addr - VID_BASE_ADDR, v);
            return;
        }
        if let Some(o) = Self::ram_off(addr)
            && o + 3 <= RAM_SIZE
        {
            self.ram[o..o + 4].copy_from_slice(&v.to_le_bytes());
            self.dirty = true;
        }
    }

    fn step(&mut self, uart: &mut Uart, video: &mut VideoRegs) {
        let word = self.rw(self.pc, uart, video);
        let pc = self.pc;

        // Low 2 bits == 11 → 32-bit instruction.  Anything else → RV32C (16-bit).
        if word & 3 != 3 {
            self.pc = pc.wrapping_add(2);
            self.exec_c(word as u16, pc, uart, video);
            self.regs[0] = 0;
            return;
        }

        let inst = word;
        let opcode = inst & 0x7F;
        let rd = ((inst >> 7) & 0x1F) as usize;
        let f3 = (inst >> 12) & 0x7;
        let rs1 = ((inst >> 15) & 0x1F) as usize;
        let rs2 = ((inst >> 20) & 0x1F) as usize;
        let f7 = inst >> 25;
        let imm_i = ((inst as i32) >> 20) as u32;
        self.pc = pc.wrapping_add(4);

        macro_rules! r {
            ($x:expr) => {
                self.regs[$x]
            };
        }
        macro_rules! wr {
            ($x:expr, $v:expr) => {
                if $x != 0 {
                    self.regs[$x] = $v;
                }
            };
        }

        match opcode {
            0x37 => wr!(rd, inst & 0xFFFF_F000),
            0x17 => wr!(rd, pc.wrapping_add(inst & 0xFFFF_F000)),
            0x6F => {
                let imm = sign_ext(
                    ((inst >> 31) & 1) << 20
                        | ((inst >> 12) & 0xFF) << 12
                        | ((inst >> 20) & 1) << 11
                        | ((inst >> 21) & 0x3FF) << 1,
                    21,
                );
                wr!(rd, self.pc);
                self.pc = pc.wrapping_add(imm);
            }
            0x67 => {
                let t = r!(rs1).wrapping_add(imm_i) & !1;
                wr!(rd, self.pc);
                self.pc = t;
            }
            0x63 => {
                let imm = sign_ext(
                    ((inst >> 31) & 1) << 12
                        | ((inst >> 7) & 1) << 11
                        | ((inst >> 25) & 0x3F) << 5
                        | ((inst >> 8) & 0xF) << 1,
                    13,
                );
                let taken = match f3 {
                    0 => r!(rs1) == r!(rs2),
                    1 => r!(rs1) != r!(rs2),
                    4 => (r!(rs1) as i32) < (r!(rs2) as i32),
                    5 => (r!(rs1) as i32) >= (r!(rs2) as i32),
                    6 => r!(rs1) < r!(rs2),
                    7 => r!(rs1) >= r!(rs2),
                    _ => false,
                };
                if taken {
                    self.pc = pc.wrapping_add(imm);
                }
            }
            0x03 => {
                let addr = r!(rs1).wrapping_add(imm_i);
                let v = match f3 {
                    0 => self.rb(addr, uart, video) as i8 as u32,
                    1 => {
                        let lo = self.rb(addr, uart, video) as u32;
                        let hi = self.rb(addr + 1, uart, video) as u32;
                        (((hi << 8) | lo) as i16) as u32
                    }
                    2 => self.rw(addr, uart, video),
                    4 => self.rb(addr, uart, video) as u32,
                    5 => {
                        let lo = self.rb(addr, uart, video) as u32;
                        let hi = self.rb(addr + 1, uart, video) as u32;
                        (hi << 8) | lo
                    }
                    _ => 0,
                };
                wr!(rd, v);
            }
            0x23 => {
                let imm = sign_ext(((inst >> 25) & 0x7F) << 5 | (inst >> 7) & 0x1F, 12);
                let addr = r!(rs1).wrapping_add(imm);
                match f3 {
                    0 => self.wb(addr, r!(rs2) as u8, uart, video),
                    1 => {
                        self.wb(addr, r!(rs2) as u8, uart, video);
                        self.wb(addr + 1, (r!(rs2) >> 8) as u8, uart, video);
                    }
                    2 => self.ww(addr, r!(rs2), uart, video),
                    _ => {}
                }
                self.dirty = true; // any store, including MMIO
            }
            0x13 => {
                let sh = imm_i & 0x1F;
                let v = match f3 {
                    0 => r!(rs1).wrapping_add(imm_i),
                    1 => r!(rs1) << sh,
                    2 => ((r!(rs1) as i32) < imm_i as i32) as u32,
                    3 => (r!(rs1) < imm_i) as u32,
                    4 => r!(rs1) ^ imm_i,
                    5 => {
                        if f7 == 0x20 {
                            ((r!(rs1) as i32) >> sh) as u32
                        } else {
                            r!(rs1) >> sh
                        }
                    }
                    6 => r!(rs1) | imm_i,
                    7 => r!(rs1) & imm_i,
                    _ => 0,
                };
                wr!(rd, v);
            }
            0x33 => {
                let v = match (f3, f7) {
                    (0, 0x00) => r!(rs1).wrapping_add(r!(rs2)),
                    (0, 0x20) => r!(rs1).wrapping_sub(r!(rs2)),
                    (1, 0x00) => r!(rs1) << (r!(rs2) & 0x1F),
                    (2, 0x00) => ((r!(rs1) as i32) < (r!(rs2) as i32)) as u32,
                    (3, 0x00) => (r!(rs1) < r!(rs2)) as u32,
                    (4, 0x00) => r!(rs1) ^ r!(rs2),
                    (5, 0x00) => r!(rs1) >> (r!(rs2) & 0x1F),
                    (5, 0x20) => ((r!(rs1) as i32) >> (r!(rs2) & 0x1F)) as u32,
                    (6, 0x00) => r!(rs1) | r!(rs2),
                    (7, 0x00) => r!(rs1) & r!(rs2),
                    (0, 0x01) => (r!(rs1) as i64).wrapping_mul(r!(rs2) as i64) as u32,
                    (1, 0x01) => {
                        ((r!(rs1) as i32 as i64).wrapping_mul(r!(rs2) as i32 as i64) >> 32) as u32
                    }
                    (2, 0x01) => {
                        ((r!(rs1) as i32 as i64).wrapping_mul(r!(rs2) as u64 as i64) >> 32) as u32
                    }
                    (3, 0x01) => ((r!(rs1) as u64).wrapping_mul(r!(rs2) as u64) >> 32) as u32,
                    (4, 0x01) => {
                        if r!(rs2) == 0 {
                            u32::MAX
                        } else if r!(rs1) == 0x8000_0000 && r!(rs2) == u32::MAX {
                            0x8000_0000
                        } else {
                            ((r!(rs1) as i32).wrapping_div(r!(rs2) as i32)) as u32
                        }
                    }
                    (5, 0x01) => {
                        if r!(rs2) == 0 {
                            u32::MAX
                        } else {
                            r!(rs1).wrapping_div(r!(rs2))
                        }
                    }
                    (6, 0x01) => {
                        if r!(rs2) == 0 {
                            r!(rs1)
                        } else if r!(rs1) == 0x8000_0000 && r!(rs2) == u32::MAX {
                            0
                        } else {
                            ((r!(rs1) as i32).wrapping_rem(r!(rs2) as i32)) as u32
                        }
                    }
                    (7, 0x01) => {
                        if r!(rs2) == 0 {
                            r!(rs1)
                        } else {
                            r!(rs1).wrapping_rem(r!(rs2))
                        }
                    }
                    _ => 0,
                };
                wr!(rd, v);
            }
            _ => {
                // WFI: opcode 0x73, funct12 = 0x105 (bits 31:20)
                if opcode == 0x73 && (inst >> 20) == 0x105 {
                    self.wfi_waiting = true;
                }
            }
        }
        self.regs[0] = 0;
    }

    // ── RV32C decoder ─────────────────────────────────────────────────────────
    // Every compressed instruction decodes to exactly the same semantics as
    // a standard 32-bit instruction — no new operations, just a denser encoding.
    // `pc` is the address of the compressed instruction (before the +2 advance).
    fn exec_c(&mut self, ci: u16, pc: u32, uart: &mut Uart, video: &mut VideoRegs) {
        // Helpers
        let quad = ci & 3;
        let f3 = (ci >> 13) as u32 & 7;
        // "Compressed register" 3-bit field → x8..x15
        let cr1 = |ci: u16| ((ci >> 7) & 7) as usize + 8; // rs1' / rd'
        let cr2 = |ci: u16| ((ci >> 2) & 7) as usize + 8; // rs2'

        macro_rules! r {
            ($x:expr) => {
                self.regs[$x]
            };
        }
        macro_rules! wr {
            ($x:expr, $v:expr) => {
                if $x != 0 {
                    self.regs[$x] = $v;
                }
            };
        }

        match (quad, f3) {
            // ── Quadrant 0 ───────────────────────────────────────────────────
            // C.ADDI4SPN  rd' = sp + nzuimm
            (0, 0) => {
                let imm = (((ci as u32 >> 11) & 3) << 4)   // ci[12:11] → imm[5:4]
                        | (((ci as u32 >>  7) & 15) << 6)   // ci[10:7]  → imm[9:6]
                        | (((ci as u32 >>  6) &  1) << 2)   // ci[6]     → imm[2]
                        | (((ci as u32 >>  5) &  1) << 3); // ci[5]     → imm[3]
                wr!(cr2(ci), r!(2).wrapping_add(imm));
            }
            // C.LW  rd' = mem[rs1' + uimm]
            (0, 2) => {
                let imm = (((ci as u32 >>  10) & 7) << 3)  // imm[5:3]
                        | (((ci as u32 >>   6) & 1) << 2)  // imm[2]
                        | (((ci as u32 >>   5) & 1) << 6); // imm[6]
                let addr = r!(cr1(ci)).wrapping_add(imm);
                wr!(cr2(ci), self.rw(addr, uart, video));
            }
            // C.SW  mem[rs1' + uimm] = rs2'
            (0, 6) => {
                let imm = (((ci as u32 >> 10) & 7) << 3)
                    | (((ci as u32 >> 6) & 1) << 2)
                    | (((ci as u32 >> 5) & 1) << 6);
                let addr = r!(cr1(ci)).wrapping_add(imm);
                self.ww(addr, r!(cr2(ci)), uart, video);
            }

            // ── Quadrant 1 ───────────────────────────────────────────────────
            // C.ADDI / C.NOP
            (1, 0) => {
                let rd = ((ci >> 7) & 0x1F) as usize;
                let imm = sign_ext((((ci >> 12) & 1) << 5 | ((ci >> 2) & 0x1F)) as u32, 6);
                wr!(rd, r!(rd).wrapping_add(imm));
            }
            // C.JAL (RV32-only): x1 = pc+2; pc += imm
            (1, 1) => {
                let imm = c_j_imm(ci);
                wr!(1, self.pc); // self.pc already = pc+2
                self.pc = pc.wrapping_add(imm);
            }
            // C.LI  rd = sign_ext(imm, 6)
            (1, 2) => {
                let rd = ((ci >> 7) & 0x1F) as usize;
                let imm = sign_ext((((ci >> 12) & 1) << 5 | ((ci >> 2) & 0x1F)) as u32, 6);
                wr!(rd, imm);
            }
            // C.LUI / C.ADDI16SP
            (1, 3) => {
                let rd = ((ci >> 7) & 0x1F) as usize;
                if rd == 2 {
                    // C.ADDI16SP
                    let imm = sign_ext(
                        (((ci as u32 >> 12) & 1) << 9)
                            | (((ci as u32 >> 6) & 1) << 4)
                            | (((ci as u32 >> 5) & 1) << 6)
                            | (((ci as u32 >> 3) & 3) << 7)
                            | (((ci as u32 >> 2) & 1) << 5),
                        10,
                    );
                    wr!(2, r!(2).wrapping_add(imm));
                } else {
                    // C.LUI
                    let imm = sign_ext(
                        (((ci as u32 >> 12) & 1) << 17) | (((ci as u32 >> 2) & 0x1F) << 12),
                        18,
                    );
                    wr!(rd, imm);
                }
            }
            // C.SRLI / C.SRAI / C.ANDI / C.SUB / C.XOR / C.OR / C.AND
            (1, 4) => {
                let rsd = cr1(ci);
                let op = (ci >> 10) & 3;
                match op {
                    0 => {
                        // C.SRLI
                        let sh = ((((ci >> 12) & 1) << 5) | ((ci >> 2) & 0x1F)) as u32;
                        wr!(rsd, r!(rsd) >> sh);
                    }
                    1 => {
                        // C.SRAI
                        let sh = ((((ci >> 12) & 1) << 5) | ((ci >> 2) & 0x1F)) as u32;
                        wr!(rsd, ((r!(rsd) as i32) >> sh) as u32);
                    }
                    2 => {
                        // C.ANDI
                        let imm = sign_ext((((ci >> 12) & 1) << 5 | ((ci >> 2) & 0x1F)) as u32, 6);
                        wr!(rsd, r!(rsd) & imm);
                    }
                    3 => {
                        let rsd2 = cr2(ci);
                        match (ci >> 5) & 3 {
                            0 => wr!(rsd, r!(rsd).wrapping_sub(r!(rsd2))), // C.SUB
                            1 => wr!(rsd, r!(rsd) ^ r!(rsd2)),             // C.XOR
                            2 => wr!(rsd, r!(rsd) | r!(rsd2)),             // C.OR
                            _ => wr!(rsd, r!(rsd) & r!(rsd2)),             // C.AND
                        }
                    }
                    _ => {}
                }
            }
            // C.J  pc += imm
            (1, 5) => {
                self.pc = pc.wrapping_add(c_j_imm(ci));
            }
            // C.BEQZ
            (1, 6) if r!(cr1(ci)) == 0 => {
                self.pc = pc.wrapping_add(c_b_imm(ci));
            }
            // C.BNEZ
            (1, 7) if r!(cr1(ci)) != 0 => {
                self.pc = pc.wrapping_add(c_b_imm(ci));
            }

            // ── Quadrant 2 ───────────────────────────────────────────────────
            // C.SLLI
            (2, 0) => {
                let rd = ((ci >> 7) & 0x1F) as usize;
                let sh = ((((ci >> 12) & 1) << 5) | ((ci >> 2) & 0x1F)) as u32;
                wr!(rd, r!(rd) << sh);
            }
            // C.LWSP  rd = mem[sp + uimm]
            (2, 2) => {
                let rd = ((ci >> 7) & 0x1F) as usize;
                let imm = (((ci >> 12) & 1) << 5) as u32
                    | (((ci >> 4) & 7) << 2) as u32
                    | (((ci >> 2) & 3) << 6) as u32;
                wr!(rd, self.rw(r!(2).wrapping_add(imm), uart, video));
            }
            // C.JR / C.MV / C.EBREAK / C.JALR / C.ADD
            (2, 4) => {
                let rd = ((ci >> 7) & 0x1F) as usize;
                let rs2 = ((ci >> 2) & 0x1F) as usize;
                if (ci >> 12) & 1 == 0 {
                    if rs2 == 0 {
                        // C.JR: pc = rs1  (rd field holds rs1)
                        self.pc = r!(rd) & !1;
                    } else {
                        // C.MV: rd = rs2
                        wr!(rd, r!(rs2));
                    }
                } else {
                    if rd == 0 && rs2 == 0 {
                        // C.EBREAK — treat as nop
                    } else if rs2 == 0 {
                        // C.JALR: t = rs1; x1 = pc; pc = t
                        let t = r!(rd);
                        wr!(1, self.pc); // self.pc already = pc+2
                        self.pc = t & !1;
                    } else {
                        // C.ADD: rd = rd + rs2
                        wr!(rd, r!(rd).wrapping_add(r!(rs2)));
                    }
                }
            }
            // C.SWSP  mem[sp + uimm] = rs2
            (2, 6) => {
                let rs2 = ((ci >> 2) & 0x1F) as usize;
                let imm = (((ci >> 9) & 0xF) << 2) as u32 | (((ci >> 7) & 3) << 6) as u32;
                self.ww(r!(2).wrapping_add(imm), r!(rs2), uart, video);
            }

            _ => {} // unimplemented or RVC float — treat as nop
        }
    }
}

fn sign_ext(v: u32, bits: u32) -> u32 {
    let shift = 32 - bits;
    (((v << shift) as i32) >> shift) as u32
}

/// RV32C J-type immediate (11-bit signed, scrambled across ci[12:2]).
fn c_j_imm(ci: u16) -> u32 {
    let ci = ci as u32;
    sign_ext(
        ((ci >> 12) & 1) << 11   // ci[12] → imm[11]
        | ((ci >> 11) & 1) << 4  // ci[11] → imm[4]
        | ((ci >>  9) & 3) << 8  // ci[10:9] → imm[9:8]
        | ((ci >>  8) & 1) << 10 // ci[8]  → imm[10]
        | ((ci >>  7) & 1) << 6  // ci[7]  → imm[6]
        | ((ci >>  6) & 1) << 7  // ci[6]  → imm[7]
        | ((ci >>  3) & 7) << 1  // ci[5:3] → imm[3:1]
        | ((ci >>  2) & 1) << 5, // ci[2]  → imm[5]
        12,
    )
}

/// RV32C branch immediate (8-bit signed, scrambled across ci[12:2]).
fn c_b_imm(ci: u16) -> u32 {
    let ci = ci as u32;
    sign_ext(
        ((ci >> 12) & 1) << 8   // ci[12] → imm[8]
        | ((ci >> 10) & 3) << 3 // ci[11:10] → imm[4:3]
        | ((ci >>  5) & 3) << 6 // ci[6:5]   → imm[7:6]
        | ((ci >>  3) & 3) << 1 // ci[4:3]   → imm[2:1]
        | ((ci >>  2) & 1) << 5, // ci[2]     → imm[5]
        9,
    )
}

// ── State file format ─────────────────────────────────────────────────────────
//
// Pure TLV — every field is a chunk:
//   [tag(4)][length(4)][payload(length bytes)]
//
// The first chunk MUST be "MAGC": payload = "RV32SAVE" + version(u32 le).
// Unknown chunks are skipped — the format is forward/backward compatible.
// Bump STATE_VERSION only when a chunk payload layout changes incompatibly.
//
// Non-addressable chunks (MAGC, CPU ): payload is device-specific.
//
// Addressable chunks (RAM , VID , ...): payload carries a 12-byte subheader
// followed by init_data:
//
//   [base_addr(4)]   where in the address space this device lives
//   [device_size(4)] full extent of the device; may exceed len(init_data),
//                    bytes beyond init_data are implicitly zero
//   [flags(4)]       reserved, must be 0; allows per-instance config later
//   [init_data...]   chunk_length − 12 bytes of initialisation data
//
// Multiple instances of an addressable chunk type (e.g. two RAM  segments)
// are distinguished solely by base_addr.

const STATE_MAGIC: &[u8; 8] = b"RV32SAVE";
const STATE_VERSION: u32 = 2;

// Subheader size for addressable chunks.
const ADDR_HDR: usize = 12;

fn chunk_write(out: &mut Vec<u8>, tag: &[u8; 4], payload: &[u8]) {
    out.extend_from_slice(tag);
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(payload);
}

/// Write an addressable chunk: subheader + init_data.
fn chunk_write_addr(
    out: &mut Vec<u8>,
    tag: &[u8; 4],
    base_addr: u32,
    device_size: u32,
    flags: u32,
    init_data: &[u8],
) {
    let total = ADDR_HDR + init_data.len();
    out.extend_from_slice(tag);
    out.extend_from_slice(&(total as u32).to_le_bytes());
    out.extend_from_slice(&base_addr.to_le_bytes());
    out.extend_from_slice(&device_size.to_le_bytes());
    out.extend_from_slice(&flags.to_le_bytes());
    out.extend_from_slice(init_data);
}

/// Parse the 12-byte subheader from an addressable chunk payload.
/// Returns (base_addr, device_size, flags, init_data) or None if too short.
fn parse_addr_hdr(payload: &[u8]) -> Option<(u32, u32, u32, &[u8])> {
    if payload.len() < ADDR_HDR {
        return None;
    }
    let base = u32::from_le_bytes(payload[0..4].try_into().unwrap());
    let dsize = u32::from_le_bytes(payload[4..8].try_into().unwrap());
    let flags = u32::from_le_bytes(payload[8..12].try_into().unwrap());
    Some((base, dsize, flags, &payload[ADDR_HDR..]))
}

/// Validates the leading MAGC chunk and returns an iterator over the rest.
fn chunks(data: &[u8]) -> Option<ChunkIter<'_>> {
    let mut iter = ChunkIter { data };
    match iter.next() {
        Some((b"MAGC", payload)) if payload.len() >= 12 => {
            if &payload[0..8] != STATE_MAGIC {
                return None;
            }
            let version = u32::from_le_bytes(payload[8..12].try_into().unwrap());
            if version != STATE_VERSION {
                let msg = format!(
                    "Cannot load state: file version {} is not compatible with \
                     emulator version {}.\nPlease reset or load a compatible file.",
                    version, STATE_VERSION
                );
                if let Some(win) = web_sys::window() {
                    let _ = win.alert_with_message(&msg);
                }
                return None;
            }
            Some(iter)
        }
        _ => None,
    }
}

struct ChunkIter<'a> {
    data: &'a [u8],
}

impl<'a> Iterator for ChunkIter<'a> {
    type Item = (&'a [u8; 4], &'a [u8]);
    fn next(&mut self) -> Option<Self::Item> {
        if self.data.len() < 8 {
            return None;
        }
        let tag: &[u8; 4] = self.data[0..4].try_into().unwrap();
        let len = u32::from_le_bytes(self.data[4..8].try_into().unwrap()) as usize;
        if self.data.len() < 8 + len {
            return None;
        }
        let payload = &self.data[8..8 + len];
        self.data = &self.data[8 + len..];
        Some((tag, payload))
    }
}

struct App {
    ctx: CanvasRenderingContext2d,
    framebuffer_rgba: Vec<u8>,
    cpu: RiscVCpu,
    uart: Uart,
    video: VideoRegs,
    last_save: f64,
    last_log: f64,
    // Adaptive cycle budget
    perf_label: web_sys::HtmlElement,
    cycles_per_frame: u64,
    frame_start: f64,
    // iOS soft toolbar modifier state
    ios_ctrl: bool,
    ios_alt: bool,
}

impl App {
    fn new(
        ctx: CanvasRenderingContext2d,
        perf_label: web_sys::HtmlElement,
        initial_state: Option<Vec<u8>>,
    ) -> Self {
        let mut cpu = RiscVCpu::new();
        let mut video = VideoRegs::new();
        if let Some(data) = initial_state {
            let _ = Self::decode_state(&mut cpu, &mut video, &data);
        } else {
            cpu.load_demo();
        }
        let rgba_len = (video.width * video.height) as usize * 4;
        Self {
            ctx,
            framebuffer_rgba: vec![0u8; rgba_len],
            cpu,
            uart: Uart::new(),
            video,
            last_save: 0.0,
            last_log: 0.0,
            perf_label,
            cycles_per_frame: 100_000, // conservative starting budget; adapts quickly
            frame_start: 0.0,
            ios_ctrl: false,
            ios_alt: false,
        }
    }

    fn decode_state(cpu: &mut RiscVCpu, video: &mut VideoRegs, data: &[u8]) -> Result<(), String> {
        let iter = chunks(data).ok_or_else(|| "unrecognised state format".to_string())?;
        for (tag, payload) in iter {
            match tag {
                b"CPU " => {
                    if payload.len() < 128 {
                        continue;
                    }
                    let u32le =
                        |o: usize| u32::from_le_bytes(payload[o..o + 4].try_into().unwrap());
                    cpu.pc = u32le(0);
                    cpu.regs[0] = 0;
                    for i in 1..32usize {
                        cpu.regs[i] = u32le(i * 4);
                    }
                }
                b"RAM " => {
                    let Some((_base, device_size, _flags, init_data)) = parse_addr_hdr(payload)
                    else {
                        continue;
                    };
                    // Route by base_addr when multiple RAM segments are supported.
                    // For now accept only the single fixed segment.
                    let copy_len = init_data.len().min(RAM_SIZE);
                    cpu.ram[..copy_len].copy_from_slice(&init_data[..copy_len]);
                    // Zero any remainder within device_size not covered by init_data.
                    let zero_end = (device_size as usize).min(RAM_SIZE);
                    if zero_end > copy_len {
                        cpu.ram[copy_len..zero_end].fill(0);
                    }
                }
                b"VID " => {
                    let Some((_base, _device_size, _flags, init_data)) = parse_addr_hdr(payload)
                    else {
                        continue;
                    };
                    if init_data.len() < 20 {
                        continue;
                    }
                    let u32le =
                        |o: usize| u32::from_le_bytes(init_data[o..o + 4].try_into().unwrap());
                    video.sh_width = u32le(0).max(1);
                    video.sh_height = u32le(4).max(1);
                    video.sh_base = u32le(8);
                    video.sh_offset = u32le(12);
                    video.frame = u32le(16);
                    video.width = video.sh_width;
                    video.height = video.sh_height;
                    video.base = video.sh_base;
                    video.offset = video.sh_offset;
                }
                _ => {} // unknown chunk — skip
            }
        }
        Ok(())
    }

    fn export_state(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(5 * 8 + 12 + 128 + ADDR_HDR + 20 + ADDR_HDR + RAM_SIZE);
        // MAGC — must be first, non-addressable
        let mut magc = Vec::with_capacity(12);
        magc.extend_from_slice(STATE_MAGIC);
        magc.extend_from_slice(&STATE_VERSION.to_le_bytes());
        chunk_write(&mut out, b"MAGC", &magc);
        // CPU  — non-addressable: [pc(4)][x1..x31(4 each)]
        let mut cpu_payload = Vec::with_capacity(128);
        cpu_payload.extend_from_slice(&self.cpu.pc.to_le_bytes());
        for i in 1..32 {
            cpu_payload.extend_from_slice(&self.cpu.regs[i].to_le_bytes());
        }
        chunk_write(&mut out, b"CPU ", &cpu_payload);
        // VID  — addressable: base=VID_BASE_ADDR, device_size=MMIO window (5 regs)
        let mut vid_data = Vec::with_capacity(20);
        vid_data.extend_from_slice(&self.video.sh_width.to_le_bytes());
        vid_data.extend_from_slice(&self.video.sh_height.to_le_bytes());
        vid_data.extend_from_slice(&self.video.sh_base.to_le_bytes());
        vid_data.extend_from_slice(&self.video.sh_offset.to_le_bytes());
        vid_data.extend_from_slice(&self.video.frame.to_le_bytes());
        chunk_write_addr(&mut out, b"VID ", VID_BASE_ADDR, 5 * 4, 0, &vid_data);
        // RAM  — addressable: base=RAM_BASE, device_size=RAM_SIZE
        chunk_write_addr(
            &mut out,
            b"RAM ",
            RAM_BASE,
            RAM_SIZE as u32,
            0,
            &self.cpu.ram,
        );
        out
    }

    // Push a string of bytes to the UART — used for multi-byte escape sequences.
    fn push_bytes(&mut self, s: &str) {
        for c in s.chars() {
            self.uart.push_char(c);
        }
    }

    // Handle a keydown event, returning true if the key was consumed so the
    // subsequent `input` event can be suppressed.
    fn handle_keydown(
        &mut self,
        key: &str,
        code: &str,
        ctrl: bool,
        alt: bool,
        _meta: bool,
    ) -> bool {
        // Ctrl+key: map letter/symbol to control character.
        if ctrl && !alt {
            let ch = match code {
                c if c.starts_with("Key") && c.len() == 4 => {
                    let letter = c.chars().nth(3).unwrap();
                    Some((letter.to_ascii_uppercase() as u8 - b'A' + 1) as char)
                }
                "Digit2" | "Space" => Some('\x00'),       // NUL
                "Digit3" | "BracketLeft" => Some('\x1b'), // ESC
                "Digit4" | "Backslash" => Some('\x1c'),
                "Digit5" | "BracketRight" => Some('\x1d'),
                "Digit6" => Some('\x1e'),
                "Digit7" | "Minus" => Some('\x1f'),
                "Digit8" => Some('\x7f'), // DEL
                "Enter" => Some('\n'),
                "Backspace" => Some('\x08'),
                "Escape" => Some('\x1b'),
                _ => None,
            };
            if let Some(c) = ch {
                self.uart.push_char(c);
                return true;
            }
        }

        // Alt/Option+key: prefix with ESC (standard xterm behaviour).
        // On macOS, Option+key produces a composed Unicode character (e.g. å)
        // rather than key="a" + altKey=true, so we derive the base character
        // from `code` ("KeyA"→'a', "Digit1"→'1', etc.) instead of `key`.
        if alt && !ctrl {
            let base: Option<char> = match code {
                c if c.starts_with("Key") && c.len() == 4 => {
                    c.chars().nth(3).map(|ch| ch.to_ascii_lowercase())
                }
                c if c.starts_with("Digit") && c.len() == 6 => c.chars().nth(5),
                "Minus" => Some('-'),
                "Equal" => Some('='),
                "BracketLeft" => Some('['),
                "BracketRight" => Some(']'),
                "Backslash" => Some('\\'),
                "Semicolon" => Some(';'),
                "Quote" => Some('\''),
                "Backquote" => Some('`'),
                "Comma" => Some(','),
                "Period" => Some('.'),
                "Slash" => Some('/'),
                "Space" => Some(' '),
                _ => None,
            };
            if let Some(c) = base {
                self.uart.push_char('\x1b');
                self.uart.push_char(c);
                return true;
            }
        }

        // ANSI/xterm escape sequences.
        // Modifier parameter: 1=plain, 2=shift, 3=alt, 4=shift+alt,
        //                     5=ctrl, 6=shift+ctrl, 7=alt+ctrl, 8=shift+alt+ctrl
        let mods: u8 = 1  // shift — handled by input event for printables
            + if alt    { 2 } else { 0 }
            + if ctrl   { 4 } else { 0 };

        // Cursor / editing keys: SS3 form for plain, CSI with modifier otherwise.
        macro_rules! cursor {
            ($plain_ss3:expr, $csi_char:expr) => {{
                if mods == 1 {
                    self.push_bytes(concat!("\x1bO", $plain_ss3));
                } else {
                    self.push_bytes(&format!("\x1b[1;{}{}", mods, $csi_char));
                }
                true
            }};
        }
        macro_rules! csi {
            ($num:expr, $ch:expr) => {{
                if mods == 1 {
                    self.push_bytes(&format!("\x1b[{}{}", $num, $ch));
                } else {
                    self.push_bytes(&format!("\x1b[{};{}{}", $num, mods, $ch));
                }
                true
            }};
        }

        match key {
            // Plain non-printable keys
            "Enter" => {
                self.uart.push_char('\n');
                true
            }
            "Backspace" => {
                self.uart.push_char('\x7f');
                true
            } // DEL, not BS (xterm default)
            "Tab" => {
                self.uart.push_char('\t');
                true
            }
            "Escape" => {
                self.uart.push_char('\x1b');
                true
            }
            "Delete" => csi!("3", "~"),

            // Cursor keys
            "ArrowUp" => cursor!("A", "A"),
            "ArrowDown" => cursor!("B", "B"),
            "ArrowRight" => cursor!("C", "C"),
            "ArrowLeft" => cursor!("D", "D"),
            "Home" => cursor!("H", "H"),
            "End" => cursor!("F", "F"),

            // Page / insert
            "PageUp" => csi!("5", "~"),
            "PageDown" => csi!("6", "~"),
            "Insert" => csi!("2", "~"),

            // Function keys F1-F12
            "F1" => {
                self.push_bytes("\x1bOP");
                true
            }
            "F2" => {
                self.push_bytes("\x1bOQ");
                true
            }
            "F3" => {
                self.push_bytes("\x1bOR");
                true
            }
            "F4" => {
                self.push_bytes("\x1bOS");
                true
            }
            "F5" => csi!("15", "~"),
            "F6" => csi!("17", "~"),
            "F7" => csi!("18", "~"),
            "F8" => csi!("19", "~"),
            "F9" => csi!("20", "~"),
            "F10" => csi!("21", "~"),
            "F11" => csi!("23", "~"),
            "F12" => csi!("24", "~"),

            // Anything else (plain printable) — let the input event handle it.
            _ => false,
        }
    }

    fn render_fb(&mut self) -> Result<(), JsValue> {
        let w = self.video.width as usize;
        let h = self.video.height as usize;
        let total = w * h;
        let off = self.video.offset as usize;

        // YUV 4:2:0 5.6.6 requires even dimensions and a 2×2-block-aligned offset.
        debug_assert_eq!(w & 1, 0);
        debug_assert_eq!(h & 1, 0);
        debug_assert_eq!(off & 1, 0);
        debug_assert_eq!((off / w) & 1, 0);

        // Translate VID_BASE to a RAM slice index once.  If the framebuffer
        // lies outside RAM (misconfigured VID_BASE) render solid black.
        let Some(base_off) =
            RiscVCpu::ram_off(self.video.base).filter(|&b| b + total <= self.cpu.ram.len())
        else {
            self.framebuffer_rgba.fill(0);
            let img = ImageData::new_with_u8_clamped_array_and_sh(
                wasm_bindgen::Clamped(&self.framebuffer_rgba),
                w as u32,
                h as u32,
            )?;
            return self.ctx.put_image_data(&img, 0.0, 0.0);
        };
        let fb = &self.cpu.ram[base_off..base_off + total];
        let dst = &mut self.framebuffer_rgba;

        // Two ring-buffer pointers, always a width apart.
        // Advance by 2 per column-pair; wrap by subtraction (no division).
        let mut p0 = off;
        let mut p1 = if off + w < total {
            off + w
        } else {
            off + w - total
        };

        for r2 in 0..h / 2 {
            let r = r2 * 2;
            for c2 in 0..w / 2 {
                let c = c2 * 2;

                // Four bytes: (even_row, even_col), (even_row, odd_col),
                //             (odd_row,  even_col), (odd_row,  odd_col)
                let b0 = fb[p0];
                let b1 = fb[p0 + 1];
                let b2 = fb[p1];
                let b3 = fb[p1 + 1];

                // Reconstruct 6-bit U and V from the upper 3 bits of each pair.
                let u_raw = (b0 >> 5 << 3) | (b1 >> 5);
                let v_raw = (b2 >> 5 << 3) | (b3 >> 5);

                // Scale to 8-bit and centre at 0 for BT.601 (neutral = 128 → 0).
                let u_c = scale6(u_raw) as i32 - 128;
                let v_c = scale6(v_raw) as i32 - 128;

                // Precompute chroma-only fixed-point terms (×1024) shared by
                // all four pixels.  BT.601 full-swing coefficients:
                //   R = Y + 1.13983·V  → Y + (1167·v_c >> 10)
                //   G = Y - 0.39465·U - 0.58060·V → Y + ((-404·u_c - 594·v_c) >> 10)
                //   B = Y + 2.03211·U  → Y + (2081·u_c >> 10)
                let cr = 1167 * v_c;
                let cg = -404 * u_c - 594 * v_c;
                let cb = 2081 * u_c;

                // Emit four pixels, each with its own 5-bit luma.
                for (b, row, col) in [
                    (b0, r, c),
                    (b1, r, c + 1),
                    (b2, r + 1, c),
                    (b3, r + 1, c + 1),
                ] {
                    let y = scale5(b & 0x1F) as i32 * 1024;
                    let o = (row * w + col) * 4;
                    dst[o] = ((y + cr) >> 10).clamp(0, 255) as u8;
                    dst[o + 1] = ((y + cg) >> 10).clamp(0, 255) as u8;
                    dst[o + 2] = ((y + cb) >> 10).clamp(0, 255) as u8;
                    dst[o + 3] = 255;
                }

                // Advance pointers by 2, wrapping at buffer end.
                p0 += 2;
                if p0 >= total {
                    p0 -= total;
                }
                p1 += 2;
                if p1 >= total {
                    p1 -= total;
                }
            }
            // Skip the odd row already handled by p1.
            p0 += w;
            if p0 >= total {
                p0 -= total;
            }
            p1 += w;
            if p1 >= total {
                p1 -= total;
            }
        }

        let img = ImageData::new_with_u8_clamped_array_and_sh(
            wasm_bindgen::Clamped(dst),
            w as u32,
            h as u32,
        )?;
        self.ctx.put_image_data(&img, 0.0, 0.0)
    }

    fn update(&mut self, now: f64, perf: &web_sys::Performance) -> Result<(), JsValue> {
        const TARGET_HZ: f64 = 30.0;
        const TARGET_MS: f64 = 1000.0 / TARGET_HZ; // 33.33 ms
        const SAVE_INTVL: f64 = 10_000.0;
        const LOG_INTVL: f64 = 20_000.0;
        // Clamp budget adjustments to ±25% per frame to avoid wild oscillation.
        const MAX_RATIO: f64 = 1.25;
        const MIN_RATIO: f64 = 0.75;
        // Absolute floor so we never stall completely.
        const MIN_CYCLES: u64 = 1_000;

        // ── Run the cycle budget ──────────────────────────────────────────────
        // If the CPU is halted in WFI, skip the heavy loop entirely and just
        // check for a wakeup condition (UART byte available).  The CPU wakes as
        // soon as a byte arrives or unconditionally on every rendered frame so
        // interactive latency stays low.
        if self.cpu.wfi_waiting {
            if self.uart.rx_queue.is_empty() {
                // Still nothing to do — skip emulation entirely this frame.
                // Fall through to render (which will be a no-op if not dirty)
                // and to the periodic housekeeping below.
            } else {
                // A UART byte arrived — wake the CPU.
                self.cpu.wfi_waiting = false;
            }
        }

        if !self.cpu.wfi_waiting {
            // One tight loop, no clock reads inside.  This is the entire hot path.
            for _ in 0..self.cycles_per_frame {
                self.cpu.step(&mut self.uart, &mut self.video);
                if self.cpu.wfi_waiting && self.uart.rx_queue.is_empty() {
                    // CPU just executed WFI and there is nothing pending —
                    // bail out early rather than spinning through the rest of
                    // the budget as pure no-ops.
                    break;
                }
            }
        }

        // ── Render ───────────────────────────────────────────────────────────
        // latch_and_tick must always run (it advances the FRAME counter that
        // the RISC-V program reads, and clears dirty for next frame).
        self.video.latch_and_tick();
        // Wake WFI at frame boundary unconditionally so the program can poll
        // the FRAME register even when UART is silent.
        self.cpu.wfi_waiting = false;

        if self.cpu.dirty {
            self.cpu.dirty = false;

            let w = self.video.width as usize;
            let h = self.video.height as usize;
            let total = w * h;
            if let Some(canvas) = self.ctx.canvas()
                && (canvas.width() != w as u32 || canvas.height() != h as u32)
            {
                canvas.set_width(w as u32);
                canvas.set_height(h as u32);
                self.framebuffer_rgba.resize(total * 4, 0);
            }
            self.render_fb()?;

            // ── Adapt budget ─────────────────────────────────────────────────
            // Only update the cycle budget on frames where we actually did work,
            // so idle frames don't shrink the budget toward MIN_CYCLES.
            if self.frame_start > 0.0 {
                let elapsed = perf.now() - self.frame_start;
                if elapsed > 0.0 {
                    let ratio = (TARGET_MS / elapsed).clamp(MIN_RATIO, MAX_RATIO);
                    self.cycles_per_frame =
                        ((self.cycles_per_frame as f64 * ratio) as u64).max(MIN_CYCLES);
                }
            }
            self.frame_start = perf.now();
        }

        // ── Periodic logging ─────────────────────────────────────────────────
        if now - self.last_log >= LOG_INTVL {
            let mips = self.cycles_per_frame as f64 * TARGET_HZ / 1_000_000.0;
            let msg = format!(
                "{} cycles/frame  ({:.1} MIPS @ {}Hz)",
                self.cycles_per_frame, mips, TARGET_HZ as u32
            );
            web_sys::console::log_1(&msg.clone().into());
            self.perf_label.set_text_content(Some(&msg));
            self.last_log = now;
        }

        // ── Autosave ─────────────────────────────────────────────────────────
        if now - self.last_save >= SAVE_INTVL {
            let data = self.export_state();
            let _ =
                future_to_promise(
                    async move { opfs_write(&data).await.map(|_| JsValue::UNDEFINED) },
                );
            self.last_save = now;
        }
        Ok(())
    }

    fn import_state(&mut self, data: &[u8]) -> Result<(), String> {
        Self::decode_state(&mut self.cpu, &mut self.video, data)?;
        let saved = self.export_state();
        let _ =
            future_to_promise(async move { opfs_write(&saved).await.map(|_| JsValue::UNDEFINED) });
        Ok(())
    }

    fn reset_state(&mut self) {
        self.cpu = RiscVCpu::new();
        self.video = VideoRegs::new();
        self.uart = Uart::new();
        let data = self.export_state();
        self.cpu.load_demo();
        let _ =
            future_to_promise(async move { opfs_write(&data).await.map(|_| JsValue::UNDEFINED) });
    }

    // ── iOS soft-key toolbar ─────────────────────────────────────────────────
    //
    // A strip of buttons rendered below the canvas, visible only on touch
    // devices (via an injected CSS media query).  Ctrl and Alt are *sticky*:
    // one tap arms the modifier, the next character typed through the hidden
    // <input> is sent with that modifier applied, then the flag is cleared.
    // Tapping an armed modifier a second time cancels it.
    // Esc, Tab, / and - send their bytes immediately on every tap.

    fn inject_ios_toolbar_css(document: &Document) {
        let style = document
            .create_element("style")
            .unwrap()
            .dyn_into::<web_sys::HtmlElement>()
            .unwrap();
        style.set_inner_text(
            "#ios-toolbar { display: none; }\
             @media (hover: none) and (pointer: coarse) {\
                 #ios-toolbar { display: flex !important; }\
             }",
        );
        document.head().unwrap().append_child(&style).unwrap();
    }

    fn setup_ios_toolbar(app_rc: &Rc<RefCell<App>>, document: &Document) {
        Self::inject_ios_toolbar_css(document);

        let toolbar = document
            .create_element("div")
            .unwrap()
            .dyn_into::<web_sys::HtmlElement>()
            .unwrap();
        toolbar.set_id("ios-toolbar");
        {
            let s = toolbar.style();
            s.set_property("flex-wrap", "wrap").unwrap();
            s.set_property("gap", "6px").unwrap();
            s.set_property("padding", "6px 4px").unwrap();
            s.set_property("background", "#1e1e2e").unwrap();
            s.set_property("width", "100%").unwrap();
            s.set_property("box-sizing", "border-box").unwrap();
        }

        // Helper: create one styled button and attach a click closure.
        let make_btn = |label: &str,
                        id: &str,
                        document: &Document,
                        on_click: Box<dyn FnMut()>|
         -> web_sys::HtmlElement {
            let btn = document
                .create_element("button")
                .unwrap()
                .dyn_into::<web_sys::HtmlElement>()
                .unwrap();
            btn.set_inner_text(label);
            btn.set_id(id);
            // Prevent the button from stealing focus from the hidden input.
            // tabindex="-1" removes it from the tab order; mousedown
            // preventDefault stops iOS from blurring the input before click fires.
            btn.set_attribute("tabindex", "-1").unwrap();
            let mousedown_cb = Closure::wrap(Box::new(|e: web_sys::MouseEvent| {
                e.prevent_default();
            }) as Box<dyn FnMut(_)>);
            btn.add_event_listener_with_callback(
                "mousedown",
                mousedown_cb.as_ref().unchecked_ref(),
            )
            .unwrap();
            mousedown_cb.forget();
            let s = btn.style();
            s.set_property("font-family", "monospace").unwrap();
            s.set_property("font-size", "15px").unwrap();
            s.set_property("padding", "6px 14px").unwrap();
            s.set_property("border", "1px solid #555").unwrap();
            s.set_property("border-radius", "8px").unwrap();
            s.set_property("background", "#313244").unwrap();
            s.set_property("color", "#cdd6f4").unwrap();
            s.set_property("cursor", "pointer").unwrap();
            s.set_property("user-select", "none").unwrap();
            s.set_property("-webkit-user-select", "none").unwrap();
            s.set_property("touch-action", "manipulation").unwrap();
            s.set_property("min-width", "52px").unwrap();
            let closure = Closure::wrap(on_click);
            btn.add_event_listener_with_callback("click", closure.as_ref().unchecked_ref())
                .unwrap();
            closure.forget();
            btn
        };

        // ── Sticky modifier buttons ──────────────────────────────────────────

        // Ctrl
        {
            let app = Rc::clone(app_rc);
            let doc2 = document.clone();
            let cb: Box<dyn FnMut()> = Box::new(move || {
                let mut a = app.borrow_mut();
                a.ios_ctrl = !a.ios_ctrl;
                a.ios_alt = false; // mutually exclusive
                let (c, al) = (a.ios_ctrl, a.ios_alt);
                drop(a);
                App::update_modifier_buttons(&doc2, c, al);
            });
            toolbar
                .append_child(&make_btn("Ctrl", "ios-btn-ctrl", document, cb))
                .unwrap();
        }

        // Alt
        {
            let app = Rc::clone(app_rc);
            let doc2 = document.clone();
            let cb: Box<dyn FnMut()> = Box::new(move || {
                let mut a = app.borrow_mut();
                a.ios_alt = !a.ios_alt;
                a.ios_ctrl = false;
                let (c, al) = (a.ios_ctrl, a.ios_alt);
                drop(a);
                App::update_modifier_buttons(&doc2, c, al);
            });
            toolbar
                .append_child(&make_btn("Alt", "ios-btn-alt", document, cb))
                .unwrap();
        }

        // ── Direct-send keys ────────────────────────────────────────────────

        for &(label, id, bytes) in &[
            ("Esc", "ios-btn-esc", "\x1b"),
            ("Tab", "ios-btn-tab", "\t"),
            ("/", "ios-btn-slash", "/"),
            ("-", "ios-btn-minus", "-"),
        ] {
            let app = Rc::clone(app_rc);
            let bytes_owned = bytes.to_string();
            let cb: Box<dyn FnMut()> = Box::new(move || {
                app.borrow_mut().push_bytes(&bytes_owned);
            });
            toolbar
                .append_child(&make_btn(label, id, document, cb))
                .unwrap();
        }

        // Insert the toolbar immediately after the canvas element.
        let canvas = document.get_element_by_id("pixel-canvas").unwrap();
        canvas
            .parent_element()
            .unwrap()
            .insert_before(&toolbar, canvas.next_sibling().as_ref())
            .unwrap();
    }

    /// Reflect armed/unarmed state visually on the two modifier buttons.
    fn update_modifier_buttons(document: &Document, ctrl: bool, alt: bool) {
        for (id, armed) in &[("ios-btn-ctrl", ctrl), ("ios-btn-alt", alt)] {
            if let Some(el) = document.get_element_by_id(id) {
                let el = el.dyn_into::<web_sys::HtmlElement>().unwrap();
                let s = el.style();
                if *armed {
                    s.set_property("background", "#89b4fa").unwrap(); // blue accent
                    s.set_property("color", "#1e1e2e").unwrap();
                } else {
                    s.set_property("background", "#313244").unwrap();
                    s.set_property("color", "#cdd6f4").unwrap();
                }
            }
        }
    }
}

/// Scale a 5-bit luma value to 8-bit by bit-replication: 0→0, 31→255.
#[inline(always)]
fn scale5(v: u8) -> u8 {
    (v << 3) | (v >> 2)
}

/// Scale a 6-bit chroma value to 8-bit by bit-replication: 0→0, 63→255.
#[inline(always)]
fn scale6(v: u8) -> u8 {
    (v << 2) | (v >> 4)
}

// ── entry point ───────────────────────────────────────────────────────────────

#[wasm_bindgen]
pub async fn run() -> Result<(), JsValue> {
    console_error_panic_hook::set_once();
    web_sys::console::log_1(&"[rv32] starting".into());
    web_sys::console::log_1(&"[rv32] reading OPFS state".into());
    let initial_state = match opfs_read().await {
        Ok(s) => {
            web_sys::console::log_1(&format!("[rv32] OPFS read ok, state={}", s.is_some()).into());
            s
        }
        Err(e) => {
            web_sys::console::warn_1(&format!("[rv32] OPFS read failed: {:?}", e).into());
            None
        }
    };
    let window = web_sys::window().unwrap();
    let document = window.document().unwrap();
    web_sys::console::log_1(&"[rv32] calling setup_app".into());
    match setup_app(&document, &window, initial_state) {
        Ok(()) => web_sys::console::log_1(&"[rv32] setup_app ok".into()),
        Err(e) => web_sys::console::error_1(&format!("[rv32] setup_app failed: {:?}", e).into()),
    }
    Ok(())
}

// ── DOM ───────────────────────────────────────────────────────────────────────

fn setup_app(
    document: &Document,
    window: &web_sys::Window,
    initial_state: Option<Vec<u8>>,
) -> Result<(), JsValue> {
    let body = document.body().unwrap();

    // Controls bar
    let controls = document.create_element("div")?;
    controls.set_id("controls");

    let load_btn = document
        .create_element("button")?
        .dyn_into::<HtmlButtonElement>()?;
    load_btn.set_text_content(Some("📂 Load"));

    // Hidden input — fallback for browsers without showOpenFilePicker (iOS Safari)
    let upload_input = document
        .create_element("input")?
        .dyn_into::<HtmlInputElement>()?;
    upload_input.set_type("file");
    upload_input.set_id("upload-input");
    upload_input.set_accept(".riscv");

    let save_btn = document
        .create_element("button")?
        .dyn_into::<HtmlButtonElement>()?;
    save_btn.set_text_content(Some("💾 Save"));

    let reset_btn = document
        .create_element("button")?
        .dyn_into::<HtmlButtonElement>()?;
    reset_btn.set_text_content(Some("🔄 Reset"));

    controls.append_child(&load_btn)?;
    controls.append_child(&upload_input)?;
    controls.append_child(&save_btn)?;
    controls.append_child(&reset_btn)?;
    body.append_child(&controls)?;

    // Canvas
    let canvas = document
        .create_element("canvas")?
        .dyn_into::<HtmlCanvasElement>()?;
    canvas.set_width(VID_DEFAULT_WIDTH);
    canvas.set_height(VID_DEFAULT_HEIGHT);
    canvas.set_id("pixel-canvas");
    let ctx = canvas
        .get_context("2d")?
        .unwrap()
        .dyn_into::<CanvasRenderingContext2d>()?;
    ctx.set_image_smoothing_enabled(false);
    body.append_child(&canvas)?;

    // Hidden input — receives all keyboard events including the iOS virtual keyboard.
    // Must be in the DOM and not display:none / visibility:hidden to be focusable on iOS.
    let hidden_input = document
        .create_element("input")?
        .dyn_into::<HtmlInputElement>()?;
    hidden_input.set_id("hidden-input");
    hidden_input.set_type("text");
    hidden_input.set_attribute("autocomplete", "off")?;
    hidden_input.set_attribute("autocorrect", "off")?;
    hidden_input.set_attribute("autocapitalize", "off")?;
    hidden_input.set_attribute("spellcheck", "false")?;
    body.append_child(&hidden_input)?;

    // Canvas click → focus the hidden input (triggers iOS keyboard)
    {
        let hi = hidden_input.clone();
        let cb = Closure::wrap(Box::new(move || {
            let _ = hi.focus();
        }) as Box<dyn FnMut()>);
        canvas.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref())?;
        cb.forget();
    }

    // Mirror hidden-input focus state onto canvas as a CSS class
    {
        let canvas_el = canvas.clone().unchecked_into::<web_sys::Element>();
        let canvas_el2 = canvas_el.clone();
        let on_focus = Closure::wrap(Box::new(move || {
            let _ = canvas_el.set_attribute("class", "active");
        }) as Box<dyn FnMut()>);
        hidden_input
            .add_event_listener_with_callback("focus", on_focus.as_ref().unchecked_ref())?;
        on_focus.forget();

        let on_blur = Closure::wrap(Box::new(move || {
            let _ = canvas_el2.remove_attribute("class");
        }) as Box<dyn FnMut()>);
        hidden_input.add_event_listener_with_callback("blur", on_blur.as_ref().unchecked_ref())?;
        on_blur.forget();
    }

    let hint = document.create_element("div")?;
    hint.set_id("hint");
    hint.set_text_content(Some(
        "Tap/click canvas to open keyboard, then type to send to UART",
    ));
    body.append_child(&hint)?;

    // Styles
    let style = document.create_element("style")?;
    style.set_text_content(Some(
        "
        body { font-family: monospace; padding: 20px; background: #0a0a0a; color: #0f0; }
        #controls { margin-bottom: 12px; display: flex; gap: 10px; align-items: center; }
        button, .button {
            padding: 8px 16px; font-size: 13px; font-family: monospace;
            border: 2px solid #0f0; border-radius: 4px;
            background: #001100; color: #0f0; cursor: pointer;
        }
        button:hover, .button:hover { background: #002200; border-color: #0ff; }
        #upload-input { display: none; }
        #pixel-canvas {
            display: block; border: 2px solid #0f0; margin-bottom: 4px;
            image-rendering: pixelated; image-rendering: crisp-edges;
            outline: none; cursor: crosshair;
        }
        #pixel-canvas.active { border-color: #0ff; }
        #hidden-input {
            position: fixed; top: 0; left: 0; width: 1px; height: 1px;
            opacity: 0; pointer-events: none; border: none; outline: none;
            font-size: 16px;
        }
        #hint { font-size: 11px; color: #070; margin-bottom: 8px; }
        #perf { font-size: 11px; color: #050; margin-bottom: 4px; }
        @media (max-width: 639px) {
            html, body { margin: 0; padding: 0; overflow-x: hidden; }
            #controls { margin: 0; padding: 4px 6px; gap: 6px; flex-wrap: wrap; }
            button, .button { padding: 5px 10px; font-size: 11px; border-width: 1px; }
            #hint { padding: 0 6px; margin: 2px 0 4px; }
            #pixel-canvas { border: none; margin: 0; width: 100vw; height: calc(100vw * 3 / 4); }
            #pixel-canvas.active { outline: 2px solid #0ff; }
        }
    ",
    ));
    document.head().unwrap().append_child(&style)?;

    let perf_label = document
        .create_element("div")?
        .dyn_into::<web_sys::HtmlElement>()?;
    perf_label.set_id("perf");
    perf_label.set_text_content(Some("—"));
    body.append_child(&perf_label)?;

    let app = Rc::new(RefCell::new(App::new(ctx, perf_label, initial_state)));

    // ── Canvas touch handling ─────────────────────────────────────────────────
    //
    // touchstart records finger position; touchend decides what happened:
    //
    //   Swipe  — dominant axis.  Count = floor((dist - TAP_THRESHOLD) / PIXELS_PER_KEY),
    //            so the first key fires only after a full key-step of travel beyond
    //            the tap dead zone, preventing the "always at least 2" issue.
    //
    //   Tap    — travel < TAP_THRESHOLD; position maps to a 3×3 shortcut grid:
    //
    //       ┌──────────┬──────────┬──────────┐
    //       │  Home    │  PgUp    │ (focus)  │
    //       ├──────────┼──────────┼──────────┤
    //       │  Ctrl-A  │ (focus)  │  Ctrl-E  │
    //       ├──────────┼──────────┼──────────┤
    //       │ (focus)  │  PgDn    │  End     │
    //       └──────────┴──────────┴──────────┘
    {
        // Distance between consecutive arrow-key repeats.
        const PIXELS_PER_KEY: f64 = 20.0;
        // Maximum travel that still counts as a tap.
        const TAP_THRESHOLD: f64 = 10.0;

        let touch_start: Rc<RefCell<Option<(f64, f64)>>> = Rc::new(RefCell::new(None));
        let touch_start_end = touch_start.clone();

        // touchstart — record position, keep focus, stop page scroll/zoom
        let hi_ts = hidden_input.clone();
        let ts_cb = Closure::wrap(Box::new(move |e: web_sys::TouchEvent| {
            e.prevent_default();
            let _ = hi_ts.focus();
            if let Some(t) = e.touches().get(0) {
                *touch_start.borrow_mut() = Some((t.client_x() as f64, t.client_y() as f64));
            }
        }) as Box<dyn FnMut(_)>);
        canvas.add_event_listener_with_callback("touchstart", ts_cb.as_ref().unchecked_ref())?;
        ts_cb.forget();

        // touchend — classify as swipe or tap and act accordingly
        let app_touch = app.clone();
        // get_bounding_client_rect lives on Element, not HtmlCanvasElement.
        let canvas_el = canvas.clone().unchecked_into::<web_sys::Element>();
        let te_cb = Closure::wrap(Box::new(move |e: web_sys::TouchEvent| {
            e.prevent_default();
            let start = match *touch_start_end.borrow() {
                Some(s) => s,
                None => return,
            };
            *touch_start_end.borrow_mut() = None;

            let touch = match e.changed_touches().get(0) {
                Some(t) => t,
                None => return,
            };
            let ex = touch.client_x() as f64;
            let ey = touch.client_y() as f64;
            let dx = ex - start.0;
            let dy = ey - start.1;
            let dist = (dx * dx + dy * dy).sqrt();

            if dist < TAP_THRESHOLD {
                // ── Tap: map canvas-relative position to shortcut ────────────
                let rect = canvas_el.get_bounding_client_rect();
                let rx = (ex - rect.left()) / rect.width();
                let ry = (ey - rect.top()) / rect.height();

                let col = if rx < 0.33 {
                    0usize
                } else if rx < 0.67 {
                    1
                } else {
                    2
                };
                let row = if ry < 0.33 {
                    0usize
                } else if ry < 0.67 {
                    1
                } else {
                    2
                };

                let seq: Option<&str> = match (row, col) {
                    (0, 0) => Some("\x1b[H"),  // Home
                    (0, 1) => Some("\x1b[5~"), // PgUp
                    (1, 0) => Some("\x01"),    // Ctrl-A
                    (1, 2) => Some("\x05"),    // Ctrl-E
                    (2, 1) => Some("\x1b[6~"), // PgDn
                    (2, 2) => Some("\x1b[F"),  // End
                    _ => None,                 // focus-only zones
                };
                if let Some(s) = seq {
                    app_touch.borrow_mut().push_bytes(s);
                }
            } else {
                // ── Swipe: dominant axis → arrow key repeats ─────────────────
                // Subtract TAP_THRESHOLD before dividing so the first key only
                // fires after a full PIXELS_PER_KEY of travel *beyond* the dead
                // zone.  This prevents the "always at least 2 presses" problem
                // that round() caused for short flicks.
                let (seq, count) = if dx.abs() >= dy.abs() {
                    let n = ((dx.abs() - TAP_THRESHOLD) / PIXELS_PER_KEY).floor() as usize;
                    (if dx > 0.0 { "\x1b[C" } else { "\x1b[D" }, n)
                } else {
                    let n = ((dy.abs() - TAP_THRESHOLD) / PIXELS_PER_KEY).floor() as usize;
                    (if dy > 0.0 { "\x1b[B" } else { "\x1b[A" }, n)
                };
                let count = count.clamp(1, 100);
                let mut a = app_touch.borrow_mut();
                for _ in 0..count {
                    a.push_bytes(seq);
                }
            }
        }) as Box<dyn FnMut(_)>);
        canvas.add_event_listener_with_callback("touchend", te_cb.as_ref().unchecked_ref())?;
        te_cb.forget();
    }

    // iOS toolbar — injected here; hidden on non-touch via CSS media query
    App::setup_ios_toolbar(&app, document);

    // Save
    {
        let app_c = app.clone();
        let doc_c = document.clone();
        let cb = Closure::wrap(Box::new(move || {
            let data = app_c.borrow().export_state();
            let win: JsValue = web_sys::window().unwrap().into();
            // Try showSaveFilePicker (Chrome/Edge desktop); fall back to blob anchor (Safari/Firefox)
            if Reflect::get(&win, &"showSaveFilePicker".into())
                .ok()
                .filter(|v| v.is_function())
                .is_some()
            {
                let win2 = win.clone();
                let doc_c2 = doc_c.clone();
                spawn_local(async move {
                    if save_via_picker(&win2, &data).await.is_err() {
                        // picker cancelled or failed — silent
                        let _ = doc_c2; // keep alive
                    }
                });
            } else {
                save_via_blob(&doc_c, &data);
            }
        }) as Box<dyn FnMut()>);
        save_btn.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref())?;
        cb.forget();
    }

    // Load
    {
        let app_c = app.clone();
        let input_c = upload_input.clone();
        let load_cb = Closure::wrap(Box::new(move || {
            let win: JsValue = web_sys::window().unwrap().into();
            if Reflect::get(&win, &"showOpenFilePicker".into())
                .ok()
                .filter(|v| v.is_function())
                .is_some()
            {
                let app_c2 = app_c.clone();
                spawn_local(async move {
                    match load_via_picker(&win).await {
                        Ok(Some(data)) => {
                            let mut app = app_c2.borrow_mut();
                            match app.import_state(&data) {
                                Ok(()) => web_sys::console::log_1(&"State loaded.".into()),
                                Err(e) => web_sys::console::error_1(&e.into()),
                            }
                        }
                        Ok(None) => {} // cancelled
                        Err(e) => {
                            web_sys::console::error_1(&format!("Load failed: {:?}", e).into())
                        }
                    }
                });
            } else {
                // Safari fallback: clear value first so change fires even for same filename
                input_c.set_value("");
                input_c.click();
            }
        }) as Box<dyn FnMut()>);
        load_btn.add_event_listener_with_callback("click", load_cb.as_ref().unchecked_ref())?;
        load_cb.forget();

        // Hidden-input change handler (fallback for browsers without showOpenFilePicker)
        let app_c2 = app.clone();
        let change_cb = Closure::wrap(Box::new(move |e: web_sys::Event| {
            let input = e.target().unwrap().dyn_into::<HtmlInputElement>().unwrap();
            let files = input.files().unwrap();
            if files.length() == 0 {
                return;
            }
            let file = files.get(0).unwrap();
            let reader = FileReader::new().unwrap();
            let app_c3 = app_c2.clone();
            let reader_c = reader.clone();
            let onload = Closure::wrap(Box::new(move |_e: web_sys::ProgressEvent| {
                let buf = reader_c.result().unwrap();
                let arr = js_sys::Uint8Array::new(&buf);
                let data = arr.to_vec();
                let mut app = app_c3.borrow_mut();
                match app.import_state(&data) {
                    Ok(()) => web_sys::console::log_1(&"State loaded (fallback).".into()),
                    Err(e) => web_sys::console::error_1(&e.into()),
                }
            }) as Box<dyn FnMut(_)>);
            reader
                .add_event_listener_with_callback("load", onload.as_ref().unchecked_ref())
                .unwrap();
            onload.forget();
            reader.read_as_array_buffer(&file).unwrap();
        }) as Box<dyn FnMut(_)>);
        upload_input
            .add_event_listener_with_callback("change", change_cb.as_ref().unchecked_ref())?;
        change_cb.forget();
    }

    // Reset
    {
        let app_c = app.clone();
        let cb = Closure::wrap(Box::new(move || {
            app_c.borrow_mut().reset_state();
        }) as Box<dyn FnMut()>);
        reset_btn.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref())?;
        cb.forget();
    }

    // keydown — handle special keys and modifier combos; also tracks held keys.
    {
        let app_c = app.clone();
        let hi_c = hidden_input.clone();
        // We need to suppress the following `input` event when keydown consumed the key.
        // Use a shared flag cell.
        let suppress = Rc::new(RefCell::new(false));
        let suppress_c = suppress.clone();

        let keydown_cb = Closure::wrap(Box::new(move |e: KeyboardEvent| {
            let key = e.key();
            let code = e.code();
            let ctrl = e.ctrl_key();
            let alt = e.alt_key();
            let meta = e.meta_key();
            let consumed = app_c
                .borrow_mut()
                .handle_keydown(&key, &code, ctrl, alt, meta);
            if consumed {
                e.prevent_default();
                *suppress_c.borrow_mut() = true;
            } else {
                *suppress_c.borrow_mut() = false;
            }
        }) as Box<dyn FnMut(_)>);
        hidden_input
            .add_event_listener_with_callback("keydown", keydown_cb.as_ref().unchecked_ref())?;
        keydown_cb.forget();

        // input — fires for every character that reaches the hidden input.
        // Clear the input value so it never grows; extract the typed character.
        // Also apply any armed iOS sticky modifier before passing the character through.
        let app_c2 = app.clone();
        let doc_c = document.clone();
        let input_cb = Closure::wrap(Box::new(move |_e: web_sys::Event| {
            if *suppress.borrow() {
                *suppress.borrow_mut() = false;
                hi_c.set_value("");
                return;
            }
            let val = hi_c.value();
            hi_c.set_value("");
            for ch in val.chars() {
                // ── iOS sticky modifiers ─────────────────────────────────────
                let (ios_ctrl, ios_alt) = {
                    let mut a = app_c2.borrow_mut();
                    let mods = (a.ios_ctrl, a.ios_alt);
                    a.ios_ctrl = false;
                    a.ios_alt = false;
                    mods
                };
                if ios_ctrl || ios_alt {
                    // Visually un-arm the buttons now the modifier is consumed.
                    App::update_modifier_buttons(&doc_c, false, false);
                    // Synthesise a code string from the character so handle_keydown
                    // can do its normal Ctrl/Alt encoding.
                    let code = if ch.is_ascii_alphabetic() {
                        format!("Key{}", ch.to_ascii_uppercase())
                    } else {
                        match ch {
                            '-' => "Minus".to_string(),
                            '=' => "Equal".to_string(),
                            '[' => "BracketLeft".to_string(),
                            ']' => "BracketRight".to_string(),
                            '\\' => "Backslash".to_string(),
                            '1'..='9' => format!("Digit{}", ch),
                            '0' => "Digit0".to_string(),
                            _ => String::new(),
                        }
                    };
                    let consumed = app_c2.borrow_mut().handle_keydown(
                        &ch.to_string(),
                        &code,
                        ios_ctrl,
                        ios_alt,
                        false,
                    );
                    if consumed {
                        continue;
                    }
                }
                // ── end iOS sticky modifiers ─────────────────────────────────
                app_c2.borrow_mut().uart.push_char(ch);
            }
        }) as Box<dyn FnMut(_)>);
        hidden_input
            .add_event_listener_with_callback("input", input_cb.as_ref().unchecked_ref())?;
        input_cb.forget();
    }

    // rAF loop
    let perf = window.performance().unwrap();
    let window_c = window.clone();
    let raf_cb: Rc<RefCell<Option<Closure<dyn FnMut(f64)>>>> = Rc::new(RefCell::new(None));
    let raf_cb_c = raf_cb.clone();
    *raf_cb.borrow_mut() = Some(Closure::wrap(Box::new(move |now: f64| {
        if let Err(e) = app.borrow_mut().update(now, &perf) {
            web_sys::console::error_1(&format!("update error: {:?}", e).into());
        }
        window_c
            .request_animation_frame(raf_cb_c.borrow().as_ref().unwrap().as_ref().unchecked_ref())
            .unwrap();
    }) as Box<dyn FnMut(f64)>));
    window
        .request_animation_frame(raf_cb.borrow().as_ref().unwrap().as_ref().unchecked_ref())
        .unwrap();

    Ok(())
}

// ── File picker helpers ───────────────────────────────────────────────────────

async fn save_via_picker(window: &JsValue, data: &[u8]) -> Result<(), JsValue> {
    let opts = js_sys::Object::new();
    let types = js_sys::Array::new();
    let t = js_sys::Object::new();
    Reflect::set(&t, &"description".into(), &"RISC-V State".into())?;
    let accept = js_sys::Object::new();
    Reflect::set(&accept, &"application/octet-stream".into(), &{
        let a = js_sys::Array::new();
        a.push(&".riscv".into());
        a.into()
    })?;
    Reflect::set(&t, &"accept".into(), &accept)?;
    types.push(&t);
    Reflect::set(&opts, &"types".into(), &types)?;
    Reflect::set(&opts, &"suggestedName".into(), &"state.riscv".into())?;

    let picker_fn = Reflect::get(window, &"showSaveFilePicker".into())?;
    let picker_fn: &js_sys::Function = picker_fn.unchecked_ref();
    let handle = JsFuture::from(js_sys::Promise::from(picker_fn.call1(window, &opts)?)).await?;

    let writable_fn = Reflect::get(&handle, &"createWritable".into())?;
    let writable_fn: &js_sys::Function = writable_fn.unchecked_ref();
    let writable = JsFuture::from(js_sys::Promise::from(writable_fn.call0(&handle)?)).await?;

    let arr = js_sys::Uint8Array::from(data);
    let write_fn = Reflect::get(&writable, &"write".into())?;
    let write_fn: &js_sys::Function = write_fn.unchecked_ref();
    JsFuture::from(js_sys::Promise::from(write_fn.call1(&writable, &arr)?)).await?;

    let close_fn = Reflect::get(&writable, &"close".into())?;
    let close_fn: &js_sys::Function = close_fn.unchecked_ref();
    JsFuture::from(js_sys::Promise::from(close_fn.call0(&writable)?)).await?;

    Ok(())
}

fn save_via_blob(document: &Document, data: &[u8]) {
    let arr = js_sys::Uint8Array::from(data);
    let parts = js_sys::Array::new();
    parts.push(&arr.buffer());
    let opts = BlobPropertyBag::new();
    opts.set_type("application/octet-stream");
    let blob = Blob::new_with_buffer_source_sequence_and_options(&parts, &opts).unwrap();
    let url = Url::create_object_url_with_blob(&blob).unwrap();
    let a = document
        .create_element("a")
        .unwrap()
        .dyn_into::<HtmlAnchorElement>()
        .unwrap();
    a.set_href(&url);
    a.set_download("state.riscv");
    document.body().unwrap().append_child(&a).unwrap();
    a.click();
    document.body().unwrap().remove_child(&a).unwrap();
    Url::revoke_object_url(&url).unwrap();
}

async fn load_via_picker(window: &JsValue) -> Result<Option<Vec<u8>>, JsValue> {
    let opts = js_sys::Object::new();
    let types = js_sys::Array::new();
    let t = js_sys::Object::new();
    Reflect::set(&t, &"description".into(), &"RISC-V State".into())?;
    let accept = js_sys::Object::new();
    Reflect::set(&accept, &"application/octet-stream".into(), &{
        let a = js_sys::Array::new();
        a.push(&".riscv".into());
        a.into()
    })?;
    Reflect::set(&t, &"accept".into(), &accept)?;
    types.push(&t);
    Reflect::set(&opts, &"types".into(), &types)?;
    Reflect::set(&opts, &"multiple".into(), &false.into())?;

    let picker_fn = Reflect::get(window, &"showOpenFilePicker".into())?;
    let picker_fn: &js_sys::Function = picker_fn.unchecked_ref();
    let result = JsFuture::from(js_sys::Promise::from(picker_fn.call1(window, &opts)?)).await;

    let handles = match result {
        Err(e) => {
            // AbortError means user cancelled — return None, not an error.
            let name = Reflect::get(&e, &"name".into())
                .ok()
                .and_then(|v| v.as_string())
                .unwrap_or_default();
            if name == "AbortError" {
                return Ok(None);
            }
            return Err(e);
        }
        Ok(v) => v,
    };

    let handle = js_sys::Array::from(&handles).get(0);
    let file_fn = Reflect::get(&handle, &"getFile".into())?;
    let file_fn: &js_sys::Function = file_fn.unchecked_ref();
    let file = JsFuture::from(js_sys::Promise::from(file_fn.call0(&handle)?)).await?;

    let ab_fn = Reflect::get(&file, &"arrayBuffer".into())?;
    let ab_fn: &js_sys::Function = ab_fn.unchecked_ref();
    let ab = JsFuture::from(js_sys::Promise::from(ab_fn.call0(&file)?)).await?;

    Ok(Some(js_sys::Uint8Array::new(&ab).to_vec()))
}

// ── OPFS helpers ─────────────────────────────────────────────────────────────

async fn opfs_write(data: &[u8]) -> Result<(), JsValue> {
    let root = JsFuture::from(
        Reflect::get(&web_sys::window().unwrap().navigator(), &"storage".into())?
            .dyn_into::<web_sys::StorageManager>()?
            .get_directory(),
    )
    .await?;

    let file_handle = JsFuture::from(js_sys::Promise::from({
        let get_fn = Reflect::get(&root, &"getFileHandle".into())?;
        let get_fn: &js_sys::Function = get_fn.unchecked_ref();
        let opts = js_sys::Object::new();
        Reflect::set(&opts, &"create".into(), &true.into())?;
        get_fn.call2(&root, &OPFS_FILENAME.into(), &opts)?
    }))
    .await?;

    let writable = JsFuture::from(js_sys::Promise::from({
        let cw_fn = Reflect::get(&file_handle, &"createWritable".into())?;
        let cw_fn: &js_sys::Function = cw_fn.unchecked_ref();
        cw_fn.call0(&file_handle)?
    }))
    .await?;

    let arr = js_sys::Uint8Array::from(data);
    let write_fn = Reflect::get(&writable, &"write".into())?;
    let write_fn: &js_sys::Function = write_fn.unchecked_ref();
    JsFuture::from(js_sys::Promise::from(write_fn.call1(&writable, &arr)?)).await?;

    let close_fn = Reflect::get(&writable, &"close".into())?;
    let close_fn: &js_sys::Function = close_fn.unchecked_ref();
    JsFuture::from(js_sys::Promise::from(close_fn.call0(&writable)?)).await?;

    Ok(())
}

async fn opfs_read() -> Result<Option<Vec<u8>>, JsValue> {
    let root = JsFuture::from(
        Reflect::get(&web_sys::window().unwrap().navigator(), &"storage".into())?
            .dyn_into::<web_sys::StorageManager>()?
            .get_directory(),
    )
    .await?;

    let get_fn = Reflect::get(&root, &"getFileHandle".into())?;
    let get_fn: &js_sys::Function = get_fn.unchecked_ref();
    let opts = js_sys::Object::new();
    Reflect::set(&opts, &"create".into(), &false.into())?;

    let file_handle = match JsFuture::from(js_sys::Promise::from(get_fn.call2(
        &root,
        &OPFS_FILENAME.into(),
        &opts,
    )?))
    .await
    {
        Err(_) => return Ok(None), // file doesn't exist yet
        Ok(h) => h,
    };

    let file_fn = Reflect::get(&file_handle, &"getFile".into())?;
    let file_fn: &js_sys::Function = file_fn.unchecked_ref();
    let file = JsFuture::from(js_sys::Promise::from(file_fn.call0(&file_handle)?)).await?;

    let ab_fn = Reflect::get(&file, &"arrayBuffer".into())?;
    let ab_fn: &js_sys::Function = ab_fn.unchecked_ref();
    let ab = JsFuture::from(js_sys::Promise::from(ab_fn.call0(&file)?)).await?;

    Ok(Some(js_sys::Uint8Array::new(&ab).to_vec()))
}
