/* hash.c — a real memory-bound computation (freestanding RV64).
 *
 * Fill a 256 KiB buffer with an xorshift PRNG, then FNV-1a hash the whole
 * buffer 4000 times. Real integer compute + heavy load traffic + a
 * non-inlined helper call (so the whole-program translator must handle
 * jal + jalr/ret, not just internal branches).
 *
 * Result (final hash) is left in a0; exits via ecall. No libc, no globals,
 * no rodata table — the working set is a stack array.
 */
#define N (256 * 1024 / 4) /* 65536 u32 words = 256 KiB */
#define REPS 2500

static unsigned rng(unsigned *s) {
    unsigned x = *s;
    x ^= x << 13;
    x ^= x >> 17;
    x ^= x << 5;
    *s = x;
    return x;
}

__attribute__((noinline)) static unsigned long fnv1a(const unsigned *a, int n) {
    unsigned long h = 1469598103934665603UL;
    for (int i = 0; i < n; i++) {
        h ^= a[i];
        h *= 1099511628211UL;
    }
    return h;
}

void _start(void) {
    unsigned buf[N];
    unsigned s = 0x12345678u;
    for (int i = 0; i < N; i++) buf[i] = rng(&s);

    /* Serial dependence between reps: feed the running hash back into the
     * buffer so gcc cannot hoist the (pure) fnv1a call out of the loop. */
    unsigned long h = 0;
    for (int r = 0; r < REPS; r++) {
        h ^= fnv1a(buf, N);
        buf[(unsigned)r & (N - 1)] = (unsigned)h;
    }

    register long a0 asm("a0") = (long)h;
    register long a7 asm("a7") = 93; /* exit */
    asm volatile("ecall" : : "r"(a0), "r"(a7));
    __builtin_unreachable();
}
