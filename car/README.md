# Car — bare-metal RV32IMC demo

## Building

```sh
# One-time setup (stable Rust is fine — no nightly needed)
rustup target add riscv32imac-unknown-none-elf
rustup component add llvm-tools-preview   # provides rust-lld and rust-objcopy

# Build
cargo build --release --target riscv32imac-unknown-none-elf

# Verify _start is at the very beginning of the binary (should show address 0)
rust-objdump -d target/riscv32imac-unknown-none-elf/release/car-demo | head -10
# Expected first instruction: lui sp, ... or li sp, 0x20200000

# Extract flat binary (no ELF headers)
rust-objcopy -O binary \
    target/riscv32imac-unknown-none-elf/release/car-demo \
    car-demo.bin

# Create emulator state file  (run from the emulator root)
python3 ../examples/gen-state.py car-demo.riscv car-demo.bin
```

Then load `car-demo.riscv` in the emulator with the **Load** button.
Watch the browser console / UART output — you should see:

```
[car] _start reached
[car] VID_BASE set, entering loop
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
