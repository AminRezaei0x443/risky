/* callloop.c — a hot loop with a CALL in its body (freestanding RV64).
 *
 * Each iteration calls a non-inlined leaf, so the return (`jalr ra`) is an
 * INDIRECT jump: risky's per-block JIT can link direct edges but must
 * round-trip the dispatch loop on every `ret`. The trace JIT records the
 * loop once — inlining the call and guarding the return target — so the
 * whole body (caller + callee + return) becomes one Cranelift function with
 * registers live across it. This is the structure where a trace should beat
 * per-block cleanly. Register-only; result in a0.
 */
#define N 60000000L

__attribute__((noinline)) static long mix(long x) {
    return (x * 2654435761L) ^ (x >> 29);
}

void _start(void) {
    long acc = 1;
    for (long i = 0; i < N; i++) acc = mix(acc + i);

    register long a0 asm("a0") = acc;
    register long a7 asm("a7") = 93; /* exit */
    asm volatile("ecall" : : "r"(a0), "r"(a7));
    __builtin_unreachable();
}
