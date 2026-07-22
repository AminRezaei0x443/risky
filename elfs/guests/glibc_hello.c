/* Tiny glibc-static guest: proves risky runs a full glibc C runtime
 * (used to isolate the CPython bring-up bugs — see docs/bench/m25-cpython.md). */
#include <stdio.h>
int main(void) { printf("glibc hello %d\n", 6 * 7); return 0; }
