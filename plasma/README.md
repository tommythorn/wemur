# Neon Plasma — bare-metal RV32IMC demo

Full-screen animated plasma in YUV 4:2:0 5.6.6 format.
Move the targeting reticle with **WASD** or **arrow keys**.
Any other key flips the color phase for one frame (flash effect).

## How it works

The plasma is a sum of three sin waves evaluated at each 2×2 pixel block,
plus a ripple radiating outward from the cursor position.  The wave sum is
mapped to a hue angle, which is converted to U/V chroma via the color wheel.
Luma is driven by an independent slower wave so brightness varies
independently from hue, filling out the full YUV gamut.

## Building

```sh
# One-time setup (stable Rust is fine — no nightly needed)
rustup target add riscv32imac-unknown-none-elf
rustup component add llvm-tools-preview   # provides rust-lld and rust-objcopy

# Build
cargo build --release --target riscv32imac-unknown-none-elf

# Verify _start is at the very beginning of the binary (should show address 0)
rust-objdump -d target/riscv32imac-unknown-none-elf/release/plasma-demo | head -10
# Expected first instruction: lui sp, ... or li sp, 0x20200000

# Extract flat binary (no ELF headers)
rust-objcopy -O binary \
    target/riscv32imac-unknown-none-elf/release/plasma-demo \
    plasma-demo.bin

# Create emulator state file  (run from the emulator root)
python3 gen-state.py plasma-demo.riscv path/to/plasma-demo.bin
```

Then load `plasma-demo.riscv` in the emulator with the **Load** button.
Watch the browser console / UART output — you should see:

```
[plasma] _start reached
[plasma] VID_BASE set, entering loop
```

If you see `_start reached` but no frames, the vsync counter isn't advancing.
If you see nothing, the binary layout is wrong — check the objdump output above.

## Notes

* The target is `riscv32imac-unknown-none-elf` with `-C target-feature=-c`
  so the compiler emits only plain RV32IMC instructions — the emulator does
  not implement the compressed (C) extension.
* There is no `.bss` clearing in `_start` because the demo has no
  zero-initialised globals.  If you add any, clear `_bss_start.._bss_end`
  before calling any Rust code.
* `panic = "abort"` keeps the binary small; the panic handler emits a
  message to UART and halts.
