# Generate a blank template state using the chunk format.
# The emulator starts with all defaults (640x480, PC=0x20000000, SP=0x20200000)
# and the RAM chunk is zeroed.  The code binary is injected at RAM offset 0.
riscv_state.riscv: gen-state.py
	python3 gen-state.py $@

# Compile a C demo and inject its binary into a fresh state file.
%: %.c riscv_state.riscv gen-state.py
	riscv64-elf-gcc -O -march=rv32im -mabi=ilp32 -nostdlib -T link.ld -o $@.elf $@.c
	riscv64-elf-objdump -d $@.elf > $@.dis
	riscv64-elf-objcopy -O binary $@.elf $@.bin
	hexdump -C $@.bin > $@.bin.hex
	python3 gen-state.py $@.riscv $@.bin
	hexdump -C $@.riscv > $@.state.hex
