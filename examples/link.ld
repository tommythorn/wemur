ENTRY(_start)

MEMORY
{
    RAM (rwx) : ORIGIN = 0x20000000, LENGTH = 4M
}

SECTIONS
{
    . = 0x20000000;

    .text : {
        *(.text.start)   /* ensure _start lands first */
        *(.text*)
    } > RAM

    .rodata : {
        *(.rodata*)
    } > RAM

    .data : {
        *(.data*)
    } > RAM

    .bss : {
        __bss_start = .;
        *(.bss*)
        *(COMMON)
        __bss_end = .;
    } > RAM

    /* Stack grows down from 2 MB mark, leaving upper 2 MB for framebuffer */
    __stack_top = 0x20200000;
}
