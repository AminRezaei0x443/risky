/* matmul.c — a real compute+memory workload (freestanding RV64).
 *
 * 128x128 integer matrix multiply, 40 repetitions, through a non-inlined
 * helper (exercising jal + jalr/ret). Full assignment (no accumulation
 * into C across reps) so no memset-shaped zeroing loop that gcc would
 * libcall. Checksum of C is the result in a0.
 */
#define S 128
#define REPS 40

static unsigned rng(unsigned *s) {
    unsigned x = *s;
    x ^= x << 13;
    x ^= x >> 17;
    x ^= x << 5;
    *s = x;
    return x;
}

__attribute__((noinline)) static void mm(const long *A, const long *B, long *C) {
    for (int i = 0; i < S; i++)
        for (int j = 0; j < S; j++) {
            long acc = 0;
            for (int k = 0; k < S; k++) acc += A[i * S + k] * B[k * S + j];
            C[i * S + j] = acc;
        }
}

void _start(void) {
    static long A[S * S], B[S * S], C[S * S]; /* .bss, not stack */
    unsigned s = 0xdeadbeefu;
    for (int i = 0; i < S * S; i++) A[i] = (long)(int)rng(&s);
    for (int i = 0; i < S * S; i++) B[i] = (long)(int)rng(&s);

    /* Serial dependence: perturb A from the checksum each rep so gcc cannot
     * hoist the (pure) mm call out of the loop. */
    long h = 0;
    for (int r = 0; r < REPS; r++) {
        mm(A, B, C);
        h ^= C[(r * 257) % (S * S)];
        A[(r * 31) % (S * S)] ^= h;
    }
    for (int i = 0; i < S * S; i++) h ^= C[i];

    register long a0 asm("a0") = h;
    register long a7 asm("a7") = 93; /* exit */
    asm volatile("ecall" : : "r"(a0), "r"(a7));
    __builtin_unreachable();
}
