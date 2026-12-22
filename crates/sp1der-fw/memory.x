/* RP2350 on a Raspberry Pi Pico 2: 4 MiB QSPI flash, 520 KiB SRAM. */
MEMORY {
    FLASH : ORIGIN = 0x10000000, LENGTH = 4096K
    /* SRAM0 to SRAM7, striped: .data, .bss (including the capture ring) and the stack. */
    RAM : ORIGIN = 0x20000000, LENGTH = 512K
    /* SRAM8 and SRAM9, direct-mapped. Unused for now. */
    SRAM8 : ORIGIN = 0x20080000, LENGTH = 4K
    SRAM9 : ORIGIN = 0x20081000, LENGTH = 4K
}

/* The boot ROM looks for an image definition block near the start of flash. */
SECTIONS {
    .start_block : ALIGN(4)
    {
        __start_block_addr = .;
        KEEP(*(.start_block));
        KEEP(*(.boot_info));
    } > FLASH
} INSERT AFTER .vector_table;

/* Start .text after the image definition. */
_stext = ALIGN(ADDR(.start_block) + SIZEOF(.start_block), 8);

/* Picotool binary info entries. */
SECTIONS {
    .bi_entries : ALIGN(4)
    {
        __bi_entries_start = .;
        KEEP(*(.bi_entries));
        . = ALIGN(4);
        __bi_entries_end = .;
    } > FLASH
} INSERT AFTER .text;

/* Closes the boot ROM's block loop. */
SECTIONS {
    .end_block : ALIGN(4)
    {
        __end_block_addr = .;
        KEEP(*(.end_block));
    } > FLASH
} INSERT AFTER .uninit;

/* The .end_block insertion above moves the location counter back into
   FLASH, so cortex-m-rt's default `_stack_end` (taken at that counter)
   would point into flash. The stack guard (MSPLIM) needs the real bottom
   of the stack: the end of the statics in RAM. */
_stack_end = __euninit;

PROVIDE(start_to_end = __end_block_addr - __start_block_addr);
PROVIDE(end_to_start = __start_block_addr - __end_block_addr);
