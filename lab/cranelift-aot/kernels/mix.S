# mix.S — register-only arithmetic recurrence kernel (freestanding RV64).
#
# A tight multiply/xorshift recurrence: each iteration depends on the
# previous accumulator, so there is no ILP to hide latency — a fair test
# of scalar codegen quality. No memory traffic in the hot loop, so the
# whole program is translatable by the ALU/M-ext Cranelift path.
#
# Exits via `ecall` (a7=93, exit) with the low byte of the accumulator as
# the status; the full 64-bit accumulator is left in a0 for harnesses that
# read the register file directly.
    .text
    .globl _start
_start:
    li   a0, 0            # acc = 0
    li   t0, 0            # i   = 0
    li   t1, 200000000    # N   (iteration count)
    li   t2, 1000003      # multiplier (loop-invariant, hoisted)
.Lloop:
    mul  a0, a0, t2       # acc *= 1000003
    add  a0, a0, t0       # acc += i
    srli t3, a0, 13       # t3   = acc >> 13
    xor  a0, a0, t3       # acc ^= t3
    addi t0, t0, 1        # i++
    bltu t0, t1, .Lloop   # while i < N
    li   a7, 93           # __NR_exit
    ecall
