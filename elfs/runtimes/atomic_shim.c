/* Single-threaded shim for sub-word __atomic_* builtins (riscv64 has no
   native byte/halfword atomics and this musl toolchain ships no libatomic).
   The guest runs single-threaded under risky, so plain ops are sufficient. */
#include <stdint.h>
#include <stdbool.h>
#define MAKE(N, T) \
T __atomic_load_##N(const volatile void*p,int m){(void)m;return *(const volatile T*)p;} \
void __atomic_store_##N(volatile void*p,T v,int m){(void)m;*(volatile T*)p=v;} \
T __atomic_exchange_##N(volatile void*p,T v,int m){(void)m;volatile T*q=p;T o=*q;*q=v;return o;} \
bool __atomic_compare_exchange_##N(volatile void*p,void*e,T d,int s,int f){(void)s;(void)f;volatile T*q=p;T*ep=e;if(*q==*ep){*q=d;return true;}*ep=*q;return false;} \
T __atomic_fetch_add_##N(volatile void*p,T v,int m){(void)m;volatile T*q=p;T o=*q;*q=(T)(o+v);return o;} \
T __atomic_fetch_sub_##N(volatile void*p,T v,int m){(void)m;volatile T*q=p;T o=*q;*q=(T)(o-v);return o;} \
T __atomic_fetch_and_##N(volatile void*p,T v,int m){(void)m;volatile T*q=p;T o=*q;*q=(T)(o&v);return o;} \
T __atomic_fetch_or_##N(volatile void*p,T v,int m){(void)m;volatile T*q=p;T o=*q;*q=(T)(o|v);return o;} \
T __atomic_fetch_xor_##N(volatile void*p,T v,int m){(void)m;volatile T*q=p;T o=*q;*q=(T)(o^v);return o;}
MAKE(1,uint8_t)
MAKE(2,uint16_t)
