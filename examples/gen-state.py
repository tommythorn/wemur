#!/usr/bin/env python3
"""
gen-state.py  [output.riscv [code.bin]]

Generates a valid RV32SAVE chunk-format state file (version 2).

File format — pure TLV, every field is a chunk:
  tag(4) + length(u32le) + payload(length bytes)

First chunk must be MAGC: payload = "RV32SAVE" + version(u32le).

Non-addressable chunks (MAGC, CPU ): payload is device-specific.

Addressable chunks (RAM , VID , ...): payload starts with a 12-byte subheader:
  base_addr(4) + device_size(4) + flags(4)
followed by init_data. Bytes in [len(init_data), device_size) are implicitly 0.
Multiple instances of the same addressable tag are distinguished by base_addr.

Without code.bin: blank state (zeroed RAM, all defaults).
With    code.bin: binary injected at RAM offset 0 (= 0x20000000).
"""

import struct, sys

MAGIC        = b"RV32SAVE"
VERSION      = 2
RAM_SIZE     = 4 * 1024 * 1024
RAM_BASE     = 0x2000_0000
FB_BASE      = 0x2020_0000   # 2 MiB into RAM - past code/stack
VID_BASE     = 0x1000_0000
VID_W, VID_H = 640, 480

def u32(v): return struct.pack("<I", v)

def chunk(tag, payload):
    assert len(tag) == 4
    return tag + struct.pack("<I", len(payload)) + payload

def chunk_addr(tag, base_addr, device_size, flags, init_data):
    payload = u32(base_addr) + u32(device_size) + u32(flags) + init_data
    return chunk(tag, payload)

def make_state(code=None):
    ram = bytearray(RAM_SIZE)
    if code:
        ram[:len(code)] = code

    regs = [0] * 32
    regs[2] = FB_BASE
    cpu_payload = u32(RAM_BASE) + b"".join(u32(regs[i]) for i in range(1, 32))

    vid_data = u32(VID_W) + u32(VID_H) + u32(FB_BASE) + u32(0) + u32(0)

    out  = chunk(b"MAGC", MAGIC + u32(VERSION))
    out += chunk(b"CPU ", cpu_payload)
    out += chunk_addr(b"VID ", VID_BASE, 5 * 4, 0, vid_data)
    out += chunk_addr(b"RAM ", RAM_BASE, RAM_SIZE, 0, bytes(ram))
    return out

if __name__ == "__main__":
    outfile = sys.argv[1] if len(sys.argv) > 1 else "riscv_state.riscv"
    code    = open(sys.argv[2], "rb").read() if len(sys.argv) > 2 else None
    data    = make_state(code)
    open(outfile, "wb").write(data)
    suffix  = f" (code={len(code)} bytes)" if code else " (blank)"
    print(f"wrote {len(data)} bytes to {outfile}{suffix}")
