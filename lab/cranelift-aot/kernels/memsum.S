# memsum.S — memory-bound kernel (freestanding RV64).
#
# Fills a 32 KiB stack buffer once, then sums it R times. The hot loop is a
# load + add per element, so throughput is gated by memory traffic through
# the emulated address space rather than ALU — the counterpoint to mix.S.
# Uses only ld/sd + branches, so it is fully translatable once the AOT
# path handles loads/stores against the flat guest RAM.
    .text
    .globl _start
_start:
    li   t0, 4096            # B = element count (4096 * 8 = 32 KiB)
    slli t1, t0, 3           # B*8 bytes
    sub  s0, sp, t1          # base = sp - B*8  (buffer below the stack top)
    li   t2, 0               # j = 0
    mv   t3, s0              # p = base
.Lfill:                      # for j in 0..B: base[j] = j
    sd   t2, 0(t3)
    addi t2, t2, 1
    addi t3, t3, 8
    bltu t2, t0, .Lfill
    li   t4, 50000           # R = repeat count
    li   a0, 0               # acc = 0
    li   t5, 0               # r = 0
.Louter:
    li   t2, 0               # j = 0
    mv   t3, s0              # p = base
.Linner:                     # for j in 0..B: acc += base[j]
    ld   t6, 0(t3)
    add  a0, a0, t6
    addi t2, t2, 1
    addi t3, t3, 8
    bltu t2, t0, .Linner
    addi t5, t5, 1
    bltu t5, t4, .Louter     # while r < R
    li   a7, 93              # __NR_exit
    ecall
