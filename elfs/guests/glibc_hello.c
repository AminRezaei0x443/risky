/* Tiny glibc-static guest. Checks static glibc initialization independently of CPython. */
#include <stdio.h>
int main(void) { printf("glibc hello %d\n", 6 * 7); return 0; }
