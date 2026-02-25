/* Linker script for the RV32IMC emulator.
 *
 * RAM  0x2000_0000 – 0x203F_FFFF  (4 MiB)
 *   code + rodata + data start at 0x2000_0000  (PC on reset)
 *   framebuffer lives at          0x2020_0000  (2 MiB in)
 *   stack grows down from         0x2020_0000
 *
 * gen-state.py sets PC = 0x2000_0000 and SP = 0x2020_0000 before
 * handing control to _start, so no assembly prologue is needed.
 */

ENTRY(_start)

MEMORY {
    RAM : ORIGIN = 0x20000000, LENGTH = 2M
}

SECTIONS {
    /* _start must be the very first thing in the binary. */
    .text ORIGIN(RAM) : {
        KEEP(*(.text._start))
        *(.text*)
    } > RAM

    .rodata : ALIGN(4) {
        *(.rodata*)
    } > RAM

    .data : ALIGN(4) {
        *(.data*)
    } > RAM

    /* Zero-initialised data.  There is no OS to clear this; if you add
     * .bss variables you must clear them manually in _start. */
    .bss : ALIGN(4) {
        _bss_start = .;
        *(.bss*)
        *(COMMON)
        _bss_end = .;
    } > RAM

    /DISCARD/ : { *(.eh_frame*) *(.note*) }
}
