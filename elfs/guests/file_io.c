/* M18 end-to-end guest: read /data/in.txt, copy to /data/out.txt.
 * Freestanding — raw RV64 Linux syscalls, no libc. Built by build.sh;
 * exercised by crates/risky-runtime/tests/guest_file_io.rs. */
static long sys(long n, long a0, long a1, long a2, long a3) {
    register long a7 asm("a7") = n;
    register long r0 asm("a0") = a0;
    register long r1 asm("a1") = a1;
    register long r2 asm("a2") = a2;
    register long r3 asm("a3") = a3;
    asm volatile("ecall" : "+r"(r0) : "r"(r1), "r"(r2), "r"(r3), "r"(a7) : "memory");
    return r0;
}
#define SYS_openat 56
#define SYS_close  57
#define SYS_read   63
#define SYS_write  64
#define SYS_exit   93
#define AT_FDCWD   -100
#define O_WRONLY   1
#define O_CREAT    0100  /* octal 0x40 */

void _start(void) {
    static char buf[4096];
    int in = sys(SYS_openat, AT_FDCWD, (long)"/data/in.txt", 0 /*O_RDONLY*/, 0);
    if (in < 0) sys(SYS_exit, 10, 0, 0, 0);
    long n = sys(SYS_read, in, (long)buf, sizeof buf, 0);
    if (n < 0) sys(SYS_exit, 11, 0, 0, 0);
    sys(SYS_close, in, 0, 0, 0);
    int out = sys(SYS_openat, AT_FDCWD, (long)"/data/out.txt", O_WRONLY | O_CREAT, 0644);
    if (out < 0) sys(SYS_exit, 12, 0, 0, 0);
    long w = sys(SYS_write, out, (long)buf, n, 0);
    if (w != n) sys(SYS_exit, 13, 0, 0, 0);
    sys(SYS_close, out, 0, 0, 0);
    /* Also try to escape the mount — must fail with a negative fd. */
    int evil = sys(SYS_openat, AT_FDCWD, (long)"/data/../../../etc/passwd", 0, 0);
    if (evil >= 0) sys(SYS_exit, 14, 0, 0, 0);  /* escape succeeded => bug */
    sys(SYS_exit, 0, 0, 0, 0);
}
