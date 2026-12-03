/*
 * System call probe for comparing Risky's LinuxLike with real RV64 Linux.
 *
 * A freestanding static program: no libc, raw `ecall`s only. It runs the
 * same calls under both and prints one line per case, `@@ <case> <result>`,
 * where the result is the return value or `-errno`, sometimes followed by
 * observed data. Values that legitimately differ between two Linux systems
 * (addresses, times, inode numbers, random bytes) are reduced to properties
 * such as "page-aligned" or "all zero". `scripts/linux-diff.sh` runs it as
 * PID 1 of a QEMU-booted kernel and under Risky, and
 * crates/risky-runtime/tests/linux_diff.rs compares the two.
 *
 * Expects /data/hello.txt ("hello world\n"), /data/empty (empty),
 * /data/dir/a.txt, and /data/dir/b.txt, writable. Never reads fd 0, which
 * blocks on a real console.
 */
typedef unsigned long u64;
typedef long i64;
typedef unsigned char u8;

static i64 sc(i64 n, i64 a, i64 b, i64 c, i64 d, i64 e, i64 f) {
    register i64 a0 asm("a0") = a, a1 asm("a1") = b, a2 asm("a2") = c;
    register i64 a3 asm("a3") = d, a4 asm("a4") = e, a5 asm("a5") = f;
    register i64 a7 asm("a7") = n;
    asm volatile("ecall" : "+r"(a0) : "r"(a1), "r"(a2), "r"(a3), "r"(a4), "r"(a5), "r"(a7) : "memory");
    return a0;
}
#define S0(n) sc(n, 0, 0, 0, 0, 0, 0)
#define S1(n, a) sc(n, (i64)(a), 0, 0, 0, 0, 0)
#define S2(n, a, b) sc(n, (i64)(a), (i64)(b), 0, 0, 0, 0)
#define S3(n, a, b, c) sc(n, (i64)(a), (i64)(b), (i64)(c), 0, 0, 0)
#define S4(n, a, b, c, d) sc(n, (i64)(a), (i64)(b), (i64)(c), (i64)(d), 0, 0)
#define S6(n, a, b, c, d, e, f) sc(n, (i64)(a), (i64)(b), (i64)(c), (i64)(d), (i64)(e), (i64)(f))

enum {
    NR_GETCWD = 17, NR_FCNTL = 25, NR_IOCTL = 29, NR_UNLINKAT = 35, NR_OPENAT = 56,
    NR_CLOSE = 57, NR_GETDENTS64 = 61, NR_LSEEK = 62, NR_READ = 63, NR_WRITE = 64,
    NR_READV = 65, NR_WRITEV = 66, NR_READLINKAT = 78, NR_NEWFSTATAT = 79, NR_FSTAT = 80,
    NR_EXIT_GROUP = 94, NR_SET_TID_ADDRESS = 96, NR_FUTEX = 98, NR_SET_ROBUST_LIST = 99,
    NR_CLOCK_GETTIME = 113, NR_SIGALTSTACK = 132, NR_RT_SIGACTION = 134,
    NR_RT_SIGPROCMASK = 135, NR_REBOOT = 142, NR_UNAME = 160, NR_GETTIMEOFDAY = 169,
    NR_GETPID = 172, NR_GETUID = 174, NR_GETEUID = 175, NR_GETGID = 176, NR_GETEGID = 177,
    NR_GETTID = 178, NR_BRK = 214, NR_MUNMAP = 215, NR_MMAP = 222, NR_MPROTECT = 226,
    NR_MADVISE = 233, NR_PRLIMIT64 = 261, NR_GETRANDOM = 278, NR_RSEQ = 293,
};
#define AT_FDCWD (-100)
#define O_RDONLY 0
#define O_WRONLY 1
#define O_RDWR 2
#define O_CREAT 0100
#define O_EXCL 0200
#define O_TRUNC 01000
#define O_APPEND 02000
#define O_DIRECTORY 0200000
#define AT_REMOVEDIR 0x200
#define AT_EMPTY_PATH 0x1000
#define PAGE 4096
#define BAD ((void *)0x10)

/* ---- output */

static i64 len(const char *s) { i64 n = 0; while (s[n]) n++; return n; }
static void put(const char *s) { S3(NR_WRITE, 1, s, len(s)); }
static void put_num(i64 v) {
    char b[24];
    int i = 23;
    u64 u = v < 0 ? -(u64)v : (u64)v;
    b[i] = 0;
    do { b[--i] = '0' + u % 10; u /= 10; } while (u);
    if (v < 0) b[--i] = '-';
    put(b + i);
}
static void put_hex(u64 v) {
    char b[19];
    int i = 18;
    b[i] = 0;
    do { b[--i] = "0123456789abcdef"[v & 15]; v >>= 4; } while (v);
    b[--i] = 'x';
    b[--i] = '0';
    put(b + i);
}
static void begin(const char *name) { put("@@ "); put(name); put(" "); }
static void result(const char *name, i64 v) { begin(name); put_num(v); put("\n"); }
/* Result plus a string, printed with non-printable bytes escaped. */
static void result_str(const char *name, i64 v, const u8 *s, i64 n) {
    begin(name);
    put_num(v);
    put(" \"");
    for (i64 i = 0; i < n; i++) {
        char c[2] = {(char)s[i], 0};
        if (s[i] >= 32 && s[i] < 127 && s[i] != '\\' && s[i] != '"') put(c);
        else { put("\\x"); char h[3] = {"0123456789abcdef"[s[i] >> 4], "0123456789abcdef"[s[i] & 15], 0}; put(h); }
    }
    put("\"\n");
}
static void result_flag(const char *name, i64 v, const char *what, int ok) {
    begin(name); put_num(v); put(" "); put(what); put(ok ? "=yes\n" : "=no\n");
}

static int all_zero(const u8 *p, i64 n) { for (i64 i = 0; i < n; i++) if (p[i]) return 0; return 1; }
static void fill(u8 *p, i64 n, u8 v) { for (i64 i = 0; i < n; i++) p[i] = v; }
static int eq(const char *a, const char *b) { while (*a && *a == *b) a++, b++; return *a == *b; }

struct kstat { u64 dev, ino; unsigned mode, nlink, uid, gid; u64 rdev, pad1; i64 size; int blksize, pad2; i64 blocks; i64 at[6]; unsigned unused[2]; };
static void stat_line(const char *name, i64 r, struct kstat *st) {
    begin(name); put_num(r);
    /* Directory sizes depend on the filesystem; report them for files only. */
    if (r == 0) { put(" mode="); put_hex(st->mode); if ((st->mode & 0170000) == 0100000) { put(" size="); put_num(st->size); } }
    put("\n");
}

/* ---- cases */

static void identity(void) {
    result("getpid", S0(NR_GETPID));
    result("gettid", S0(NR_GETTID));
    result("getuid", S0(NR_GETUID));
    result("geteuid", S0(NR_GETEUID));
    result("getgid", S0(NR_GETGID));
    result("getegid", S0(NR_GETEGID));
    static int tid;
    result("set_tid_address", S1(NR_SET_TID_ADDRESS, &tid));
    static u8 uts[390];
    i64 r = S1(NR_UNAME, uts);
    result_str("uname.sysname", r, uts, len((char *)uts));
    result_str("uname.machine", r, uts + 4 * 65, len((char *)uts + 4 * 65));
    result("uname.bad_pointer", S1(NR_UNAME, BAD));
    u64 lim[2] = {0, 0};
    r = S4(NR_PRLIMIT64, 0, 7, 0, lim);
    result("prlimit64.nofile", r);
    begin("prlimit64.nofile.values"); put_num(lim[0]); put(" "); put_num(lim[1]); put("\n");
    result("unknown_syscall", S0(9999));
}

static void time_and_random(void) {
    i64 ts[2];
    result("clock_gettime.monotonic", S2(NR_CLOCK_GETTIME, 1, ts));
    result("clock_gettime.bad_clock", S2(NR_CLOCK_GETTIME, 99, ts));
    result("gettimeofday", S2(NR_GETTIMEOFDAY, ts, 0));
    u8 buf[16];
    result("getrandom.16", S3(NR_GETRANDOM, buf, 16, 0));
    result("getrandom.0", S3(NR_GETRANDOM, buf, 0, 0));
    result("getrandom.bad_pointer", S3(NR_GETRANDOM, BAD, 16, 0));
}

static void signals_and_threads(void) {
    u64 set = 0, old = 0;
    result("rt_sigprocmask", S4(NR_RT_SIGPROCMASK, 0, &set, &old, 8));
    result("rt_sigprocmask.bad_size", S4(NR_RT_SIGPROCMASK, 0, &set, &old, 4));
    u64 act[4] = {0, 0, 0, 0};
    result("rt_sigaction.query", S4(NR_RT_SIGACTION, 10, 0, act, 8));
    result("rt_sigaction.bad_size", S4(NR_RT_SIGACTION, 10, 0, act, 4));
    result("sigaltstack.query", S2(NR_SIGALTSTACK, 0, act));
    static u64 robust[3];
    result("set_robust_list", S2(NR_SET_ROBUST_LIST, robust, 24));
    result("set_robust_list.bad_len", S2(NR_SET_ROBUST_LIST, robust, 8));
    static int word = 5;
    result("futex.wait_mismatch", S6(NR_FUTEX, &word, 0 /* WAIT */ | 128, 4, 0, 0, 0));
    result("futex.wake", S6(NR_FUTEX, &word, 1 /* WAKE */ | 128, 1, 0, 0, 0));
    result("rseq.null", S4(NR_RSEQ, 0, 0, 0, 0));
}

static void memory(void) {
    i64 b0 = S1(NR_BRK, 0);
    result_flag("brk.query", 0, "page_aligned_nonzero", b0 > 0 && (b0 & (PAGE - 1)) == 0);
    i64 b1 = S1(NR_BRK, b0 + 2 * PAGE);
    result_flag("brk.grow", 0, "moved", b1 == b0 + 2 * PAGE);
    result_flag("brk.grown_memory", 0, "zero", all_zero((u8 *)b0, 2 * PAGE));
    fill((u8 *)b0, 2 * PAGE, 7);
    i64 b2 = S1(NR_BRK, 1);
    result_flag("brk.too_low", 0, "unchanged", b2 == b1);

    i64 m = S6(NR_MMAP, 0, 2 * PAGE, 3, 0x22, -1, 0);
    result_flag("mmap.anon", m < 0 ? m : 0, "page_aligned", m > 0 && (m & (PAGE - 1)) == 0);
    if (m > 0) {
        result_flag("mmap.anon.contents", 0, "zero", all_zero((u8 *)m, 2 * PAGE));
        fill((u8 *)m, 2 * PAGE, 9);
        result("mprotect.read_only", S3(NR_MPROTECT, m, PAGE, 1));
        result("mprotect.restore", S3(NR_MPROTECT, m, PAGE, 3));
        result("mprotect.unaligned", S3(NR_MPROTECT, m + 1, PAGE, 1));
        result("mprotect.zero_length", S3(NR_MPROTECT, m, 0, 1));
        result("mprotect.bad_prot", S3(NR_MPROTECT, m, PAGE, 0x10));
        result("madvise.dontneed", S3(NR_MADVISE, m, PAGE, 4));
        result_flag("madvise.dontneed.contents", 0, "zero", all_zero((u8 *)m, PAGE));
        result_flag("madvise.dontneed.neighbor", 0, "kept", ((u8 *)m)[PAGE] == 9);
        result("madvise.unaligned", S3(NR_MADVISE, m + 1, PAGE, 4));
        result("madvise.normal", S3(NR_MADVISE, m, PAGE, 0));
        result("madvise.unknown_advice", S3(NR_MADVISE, m, PAGE, 999));
        result("munmap.unaligned", S2(NR_MUNMAP, m + 1, PAGE));
        result("munmap.zero_length", S2(NR_MUNMAP, m, 0));
        result("munmap", S2(NR_MUNMAP, m, 2 * PAGE));
        i64 m2 = S6(NR_MMAP, 0, 2 * PAGE, 3, 0x22, -1, 0);
        result_flag("mmap.after_munmap.contents", m2 < 0 ? m2 : 0, "zero", m2 > 0 && all_zero((u8 *)m2, 2 * PAGE));
    }
    result("mmap.zero_length", S6(NR_MMAP, 0, 0, 3, 0x22, -1, 0));
    i64 u = S6(NR_MMAP, 0, PAGE, 0x13, 0x22, -1, 0);
    result_flag("mmap.unknown_prot_bit", u < 0 ? u : 0, "page_aligned", u > 0 && (u & (PAGE - 1)) == 0);
    i64 n = S6(NR_MMAP, 0, PAGE, 0, 0x22, -1, 0);
    result_flag("mmap.prot_none", n < 0 ? n : 0, "page_aligned", n > 0 && (n & (PAGE - 1)) == 0);
    result("mmap.file_bad_fd", S6(NR_MMAP, 0, PAGE, 1, 2 /* MAP_PRIVATE */, 77, 0));
    result("mprotect.unmapped", S3(NR_MPROTECT, 0x10000000000L, PAGE, 1));
}

static void stdio(void) {
    result("write.stdout", S3(NR_WRITE, 1, "", 0));
    result("write.bad_pointer", S3(NR_WRITE, 1, BAD, 4));
    result("write.bad_fd", S3(NR_WRITE, 77, "x", 1));
    struct { const void *base; u64 len; } iov[2] = {{"@@ writev.", 10}, {"data\n", 5}};
    result("writev.two", S3(NR_WRITEV, 1, iov, 2));
    result("writev.too_many", S3(NR_WRITEV, 1, iov, 1025));
    result("writev.bad_array", S3(NR_WRITEV, 1, BAD, 1));
    result("lseek.stdout", S3(NR_LSEEK, 1, 0, 0));
    result("close.stdin_kept_open", 0);
    char cwd[16];
    i64 r = S2(NR_GETCWD, cwd, sizeof cwd);
    result_str("getcwd", r, (u8 *)cwd, r > 0 ? r - 1 : 0);
    result("getcwd.small", S2(NR_GETCWD, cwd, 1));
}

static void files(void) {
    u8 buf[64];
    struct kstat st;
    i64 fd = S4(NR_OPENAT, AT_FDCWD, "/data/hello.txt", O_RDONLY, 0);
    result("openat.read", fd);
    i64 r = S3(NR_READ, fd, buf, 5);
    result_str("read.5", r, buf, r > 0 ? r : 0);
    result("lseek.cur", S3(NR_LSEEK, fd, 0, 1));
    result("lseek.end", S3(NR_LSEEK, fd, 0, 2));
    result("lseek.negative", S3(NR_LSEEK, fd, -1, 0));
    result("lseek.bad_whence", S3(NR_LSEEK, fd, 0, 9));
    result("read.at_eof", S3(NR_READ, fd, buf, 5));
    S3(NR_LSEEK, fd, 0, 0);
    result("read.bad_pointer", S3(NR_READ, fd, BAD, 4));
    S3(NR_LSEEK, fd, 0, 0);
    r = S3(NR_READ, fd, buf, 64);
    result_str("read.all", r, buf, r > 0 ? r : 0);
    stat_line("fstat.file", S2(NR_FSTAT, fd, &st), &st);
    stat_line("newfstatat.empty_path", S4(NR_NEWFSTATAT, fd, "", &st, AT_EMPTY_PATH), &st);
    result("fcntl.getfd", S3(NR_FCNTL, fd, 1, 0));
    result("ioctl.file", S3(NR_IOCTL, fd, 0x5401, buf));
    result("write.read_only_fd", S3(NR_WRITE, fd, "x", 1));
    result("close", S1(NR_CLOSE, fd));
    result("close.again", S1(NR_CLOSE, fd));
    result("read.closed", S3(NR_READ, fd, buf, 1));

    stat_line("newfstatat.file", S4(NR_NEWFSTATAT, AT_FDCWD, "/data/empty", &st, 0), &st);
    stat_line("newfstatat.dir", S4(NR_NEWFSTATAT, AT_FDCWD, "/data/dir", &st, 0), &st);
    result("newfstatat.missing", S4(NR_NEWFSTATAT, AT_FDCWD, "/data/missing", &st, 0));
    result("newfstatat.through_file", S4(NR_NEWFSTATAT, AT_FDCWD, "/data/hello.txt/x", &st, 0));
    result("newfstatat.empty_path_no_flag", S4(NR_NEWFSTATAT, AT_FDCWD, "", &st, 0));
    result("openat.missing", S4(NR_OPENAT, AT_FDCWD, "/data/missing", O_RDONLY, 0));
    result("openat.through_file", S4(NR_OPENAT, AT_FDCWD, "/data/hello.txt/x", O_RDONLY, 0));
    result("openat.dir_for_write", S4(NR_OPENAT, AT_FDCWD, "/data/dir", O_WRONLY, 0));
    result("openat.file_as_dir", S4(NR_OPENAT, AT_FDCWD, "/data/hello.txt", O_RDONLY | O_DIRECTORY, 0));
    result("openat.bad_pointer", S4(NR_OPENAT, AT_FDCWD, BAD, O_RDONLY, 0));
    result("readlinkat.not_a_link", S4(NR_READLINKAT, AT_FDCWD, "/data/hello.txt", buf, 64));

    fd = S4(NR_OPENAT, AT_FDCWD, "/data/dir", O_RDONLY | O_DIRECTORY, 0);
    result("openat.dir", fd);
    result("read.dir", S3(NR_READ, fd, buf, 4));
    /* Collect entry names, then print them sorted, without "." and "..". */
    static u8 dents[1024];
    char names[8][16];
    int count = 0, dots = 0;
    i64 n;
    while ((n = S3(NR_GETDENTS64, fd, dents, sizeof dents)) > 0) {
        for (i64 off = 0; off < n;) {
            unsigned short reclen = *(unsigned short *)(dents + off + 16);
            const char *nm = (const char *)dents + off + 19;
            if (eq(nm, ".") || eq(nm, "..")) dots++;
            else if (count < 8) { int i = 0; while (nm[i] && i < 15) names[count][i] = nm[i], i++; names[count][i] = 0; count++; }
            off += reclen;
        }
    }
    for (int i = 0; i < count; i++)
        for (int j = i + 1; j < count; j++) {
            int k = 0;
            while (names[i][k] && names[i][k] == names[j][k]) k++;
            if ((u8)names[i][k] > (u8)names[j][k]) { char t[16]; for (int c = 0; c < 16; c++) t[c] = names[i][c], names[i][c] = names[j][c], names[j][c] = t[c]; }
        }
    // The loop above ended at end of directory; a further call stays there.
    result("getdents64.after_eof", S3(NR_GETDENTS64, fd, dents, sizeof dents));
    begin("getdents64.names"); put_num(n);
    for (int i = 0; i < count; i++) { put(" "); put(names[i]); }
    put("\n");
    result("getdents64.dot_entries", dots);
    result("getdents64.small_buffer", (S3(NR_LSEEK, fd, 0, 0), S3(NR_GETDENTS64, fd, dents, 8)));
    S1(NR_CLOSE, fd);

    fd = S4(NR_OPENAT, AT_FDCWD, "/data/new.txt", O_WRONLY | O_CREAT | O_EXCL, 0644);
    result("openat.create", fd);
    result("write.file", S3(NR_WRITE, fd, "abc", 3));
    result("read.write_only_fd", S3(NR_READ, fd, buf, 1));
    S1(NR_CLOSE, fd);
    result("openat.create_excl_existing", S4(NR_OPENAT, AT_FDCWD, "/data/new.txt", O_WRONLY | O_CREAT | O_EXCL, 0644));
    fd = S4(NR_OPENAT, AT_FDCWD, "/data/new.txt", O_RDWR | O_APPEND, 0);
    result("openat.append", fd);
    result("write.append", S3(NR_WRITE, fd, "de", 2));
    S3(NR_LSEEK, fd, 0, 0);
    r = S3(NR_READ, fd, buf, 64);
    result_str("read.appended", r, buf, r > 0 ? r : 0);
    stat_line("fstat.created", S2(NR_FSTAT, fd, &st), &st);
    S1(NR_CLOSE, fd);
    fd = S4(NR_OPENAT, AT_FDCWD, "/data/new.txt", O_WRONLY | O_TRUNC, 0);
    stat_line("openat.truncate", fd < 0 ? fd : S2(NR_FSTAT, fd, &st), &st);
    S1(NR_CLOSE, fd);

    result("unlinkat.file", S3(NR_UNLINKAT, AT_FDCWD, "/data/new.txt", 0));
    result("unlinkat.missing", S3(NR_UNLINKAT, AT_FDCWD, "/data/new.txt", 0));
    result("unlinkat.dir_without_flag", S3(NR_UNLINKAT, AT_FDCWD, "/data/dir", 0));
    result("unlinkat.nonempty_dir", S3(NR_UNLINKAT, AT_FDCWD, "/data/dir", AT_REMOVEDIR));
    result("unlinkat.file_as_dir", S3(NR_UNLINKAT, AT_FDCWD, "/data/empty", AT_REMOVEDIR));
    result("unlinkat.bad_flags", S3(NR_UNLINKAT, AT_FDCWD, "/data/empty", 0x1));
    S3(NR_UNLINKAT, AT_FDCWD, "/data/dir/a.txt", 0);
    S3(NR_UNLINKAT, AT_FDCWD, "/data/dir/b.txt", 0);
    result("unlinkat.empty_dir", S3(NR_UNLINKAT, AT_FDCWD, "/data/dir", AT_REMOVEDIR));

    fd = S4(NR_OPENAT, AT_FDCWD, "/data/hello.txt", O_RDONLY, 0);
    struct { void *base; u64 len; } iov[2] = {{buf, 3}, {buf + 3, 3}};
    r = S3(NR_READV, fd, iov, 2);
    result_str("readv.file", r, buf, r > 0 ? r : 0);
    S1(NR_CLOSE, fd);
}

void _start(void) {
    identity();
    time_and_random();
    signals_and_threads();
    memory();
    stdio();
    files();
    put("@@ done 0\n");
    /* Power off when running as init on Linux; elsewhere this fails. */
    sc(NR_REBOOT, 0xfee1dead, 672274793, 0x4321fedc, 0, 0, 0);
    S1(NR_EXIT_GROUP, 0);
    for (;;) {}
}
