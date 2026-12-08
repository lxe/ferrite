ENTRY(_pvh_start)
OUTPUT_FORMAT(elf64-x86-64)
KVMA = 0xffffffff80000000;

PHDRS {
  text   PT_LOAD FLAGS(5);
  rodata PT_LOAD FLAGS(4);
  data   PT_LOAD FLAGS(6);
  note   PT_NOTE FLAGS(4);
}

SECTIONS {
  /* Load the ~18 MiB NVIDIA kernel at 32 MiB physical so it clears OVMF's
     0x800000-0x1780000 firmware regions while staying well inside boot_pdpt_high. */
  . = KVMA + 0x2000000;
  __kernel_start = .;
  .text : AT(ADDR(.text) - KVMA) {
    *(.boot.text)
    *(.text .text.*)
  } :text

  . = ALIGN(4096);
  .rodata : AT(ADDR(.rodata) - KVMA) {
    *(.rodata .rodata.*)
  } :rodata
  .note.pvh : AT(ADDR(.note.pvh) - KVMA) { KEEP(*(.note.pvh)) } :rodata :note

  . = ALIGN(4096);
  .data : AT(ADDR(.data) - KVMA) {
    *(.data.boot)
    *(.data .data.*)
    *(.got .got.*)
    . = ALIGN(8);
    __llvm_prf_data_start = .;
    KEEP(*(__llvm_prf_data))
    __llvm_prf_data_end = .;
    . = ALIGN(8);
    __llvm_prf_cnts_start = .;
    KEEP(*(__llvm_prf_cnts))
    __llvm_prf_cnts_end = .;
    . = ALIGN(8);
    __llvm_prf_names_start = .;
    KEEP(*(__llvm_prf_names))
    __llvm_prf_names_end = .;
  } :data
  . = ALIGN(4096);
  .noinit (NOLOAD) : AT(ADDR(.noinit) - KVMA) { *(.noinit) } :data
  .bss (NOLOAD) : AT(ADDR(.bss) - KVMA) {
    __bss_start = .;
    *(.bss .bss.*)
    *(COMMON)
    __bss_end = .;
  } :data
  . = ALIGN(4096);
  __kernel_end = .;

  /DISCARD/ : { *(.eh_frame*) *(.comment) *(.note.GNU-stack) }
}
