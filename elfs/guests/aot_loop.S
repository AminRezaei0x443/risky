// Small symbolized RV64 fixture for hybrid-AOT integration and fuel tests.
// It is intentionally freestanding: one counted loop followed by exit(0).

    .section .text
    .globl _start
    .type _start, @function
_start:
    li      t0, 0
    li      t1, 100000
1:
    addi    t0, t0, 1
    bne     t0, t1, 1b
    li      a0, 0
    li      a7, 93
    ecall
    ebreak
    .size _start, .-_start
