// Risky target environment for riscv-arch-test (RISCOF-style 3.x suites).
//
// Risky is a userspace runtime, not a hart with a privileged architecture,
// so this environment is deliberately M-mode free:
//
// - RVMODEL_BOOT is empty: no mtvec/satp/pmp/mstatus setup. Tests that need
//   a trap handler (they define rvtest_mtrap_routine) are excluded by
//   scripts/build-arch-tests.sh, so arch_test.h never instantiates one.
// - Completion is signalled through an HTIF-style `tohost` doubleword:
//   writing 1 means "done". Risky's `RunMode::TestRunner` polls `tohost`
//   and stops with `RunOutcome::TestSignal { raw: 1 }`; the Sail reference
//   model recognises the same symbol and exits.
// - The signature lives between `begin_signature` and `end_signature`;
//   both the harness and Sail's `--test-signature` dump that range.
//
// The F/D tests' RVTEST_FP_ENABLE still issues `csrs mstatus, ...`; that
// comes from the upstream test macros, and Risky accepts it as a stored,
// side-effect-free CSR write.
#ifndef _COMPLIANCE_MODEL_H
#define _COMPLIANCE_MODEL_H

#define RVMODEL_DATA_SECTION                                            \
        .pushsection .tohost,"aw",@progbits;                            \
        .align 8; .global tohost; tohost: .dword 0;                     \
        .align 8; .global fromhost; fromhost: .dword 0;                 \
        .popsection;

// Write the pass code with a full doubleword so the 64-bit `tohost` poll
// sees exactly 1, then spin in case the host keeps stepping.
#define RVMODEL_HALT                                                    \
        li x1, 1;                                                       \
        la t2, tohost;                                                  \
1:                                                                      \
        sd x1, 0(t2);                                                   \
        j 1b;

#define RVMODEL_BOOT

#define RVMODEL_DATA_BEGIN                                              \
        RVMODEL_DATA_SECTION                                            \
        .align 4;                                                       \
        .global begin_signature; begin_signature:

#define RVMODEL_DATA_END                                                \
        .align 4;                                                       \
        .global end_signature; end_signature:

#define RVMODEL_IO_INIT
#define RVMODEL_IO_WRITE_STR(_R, _STR)
#define RVMODEL_IO_CHECK()
#define RVMODEL_IO_ASSERT_GPR_EQ(_S, _R, _I)
#define RVMODEL_IO_ASSERT_SFPR_EQ(_F, _R, _I)
#define RVMODEL_IO_ASSERT_DFPR_EQ(_D, _R, _I)

// No interrupt controller: these are never reached because no selected
// test installs a trap handler, but defining them silences arch_test.h's
// defaults.
#define RVMODEL_SET_MSW_INT
#define RVMODEL_CLR_MSW_INT
#define RVMODEL_CLR_MTIMER_INT
#define RVMODEL_CLR_MEXT_INT
#define RVMODEL_SET_SSW_INT
#define RVMODEL_CLR_SSW_INT
#define RVMODEL_CLR_STIMER_INT
#define RVMODEL_CLR_SEXT_INT
#define RVMODEL_SET_VSW_INT
#define RVMODEL_CLR_VSW_INT
#define RVMODEL_CLR_VTIMER_INT
#define RVMODEL_CLR_VEXT_INT

#endif // _COMPLIANCE_MODEL_H
