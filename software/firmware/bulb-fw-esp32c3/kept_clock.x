/* The clock that src/board.rs keeps through a restart. It is at the very end of RTC memory, so that
   an update to firmware with other variables there still finds it. */
SECTIONS {
  .kept_clock ORIGIN(RTC_FAST) + LENGTH(RTC_FAST) - 12 (NOLOAD) : { KEEP(*(.kept_clock)) } > RTC_FAST
}
ASSERT(SIZEOF(.kept_clock) == 12, "KEPT_CLOCK in src/board.rs must fill its place in kept_clock.x");
