/* TC3xx-like memory map: cached PFLASH0 and DSPR0 of CPU0. */
ENTRY(_start)
MEMORY { PFLASH (rx) : ORIGIN = 0x80000000, LENGTH = 64K
         DSPR (rwx)  : ORIGIN = 0x70000000, LENGTH = 16K }
SECTIONS {
  .text : { *(.text*) } > PFLASH
  .rodata : { *(.rodata*) } > PFLASH
  .data : { *(.data*) } > DSPR AT > PFLASH
  .bss : { *(.bss*) *(COMMON) } > DSPR
  .cal : { *(.cal*) } > DSPR AT > PFLASH
  .ptr : { *(.ptr*) } > DSPR AT > PFLASH
  .axis : { *(.axis*) } > DSPR AT > PFLASH
  .map : { *(.map*) } > DSPR AT > PFLASH
  /DISCARD/ : { *(.ARM.exidx*) *(.ARM.attributes) *(.comment) }
}
