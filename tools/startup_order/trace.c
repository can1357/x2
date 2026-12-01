/*
 * Start-up code tracer for tools/startup_order/generate.py (ADR 0212).
 *
 * Injected into an `x2` run (DYLD_INSERT_LIBRARIES on macOS, LD_PRELOAD on Linux), it makes the
 * executable's code pages inaccessible before `main`. The first instruction run on a page then
 * faults; the handler records the address, makes that page executable again and the page the
 * same thread opened before inaccessible, so its next jump to another page faults too (one open
 * page per thread, so threads do not keep closing each other's page). The output is the
 * sequence of distinct addresses at which execution entered a page, as unslid link-time
 * addresses (what `nm` prints), one hexadecimal number per line, written as they happen so a
 * process ending in `_exit` loses nothing.
 *
 * Environment: X2_TRACE_OUT (output file, required). The program's own SIGSEGV/SIGBUS handlers
 * are not installed (sigaction is interposed), so a real crash under the tracer is fatal.
 */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <unistd.h>

#if defined(__APPLE__)
#include <crt_externs.h>
#include <mach-o/getsect.h>
#include <mach-o/loader.h>
#elif defined(__linux__)
#include <dlfcn.h>
#include <link.h>
#else
#error "macOS and Linux only"
#endif

static uintptr_t text_lo, text_hi, slide, page_size;
static __thread uintptr_t open_page;
static int out_fd = -1;

/* Open-addressed set of recorded addresses, so each is written once; threads claim slots with a
 * compare-and-swap. */
#define SEEN_BITS 21
static uintptr_t seen[1u << SEEN_BITS];

static int record(uintptr_t address) {
    uintptr_t slot = (address * 0x9E3779B97F4A7C15ull) >> (64 - SEEN_BITS);
    for (;;) {
        uintptr_t current = __atomic_load_n(&seen[slot], __ATOMIC_RELAXED);
        if (current == 0 &&
            __atomic_compare_exchange_n(&seen[slot], &current, address, 0, __ATOMIC_RELAXED,
                                        __ATOMIC_RELAXED))
            return 1;
        if (current == address) return 0;
        slot = (slot + 1) & ((1u << SEEN_BITS) - 1);
    }
}

static void on_fault(int sig, siginfo_t *info, void *context) {
    (void)context;
    uintptr_t address = (uintptr_t)info->si_addr;
    if (address < text_lo || address >= text_hi) {
        /* A real fault: die of it. */
        signal(sig, SIG_DFL);
        return;
    }
    uintptr_t page = address & ~(page_size - 1);
    mprotect((void *)page, page_size, PROT_READ | PROT_EXEC);
    if (open_page != 0 && open_page != page) mprotect((void *)open_page, page_size, PROT_NONE);
    open_page = page;
    if (record(address)) {
        char line[24];
        int n = snprintf(line, sizeof line, "%lx\n", (unsigned long)(address - slide));
        (void)!write(out_fd, line, (size_t)n);
    }
}

#if defined(__APPLE__)
static int traced_sigaction(int sig, const struct sigaction *action, struct sigaction *old) {
    if (sig == SIGSEGV || sig == SIGBUS) {
        if (old) memset(old, 0, sizeof *old);
        return 0;
    }
    return sigaction(sig, action, old);
}

__attribute__((used, section("__DATA,__interpose"))) static struct {
    const void *replacement, *original;
} interpose[] = {{(const void *)traced_sigaction, (const void *)sigaction}};

static void text_range(void) {
    const struct mach_header_64 *header = (const void *)_NSGetMachExecuteHeader();
    const struct load_command *command = (const void *)(header + 1);
    for (uint32_t i = 0; i < header->ncmds; i++) {
        const struct segment_command_64 *segment = (const void *)command;
        if (command->cmd == LC_SEGMENT_64 && strcmp(segment->segname, "__TEXT") == 0) {
            slide = (uintptr_t)header - (uintptr_t)segment->vmaddr;
            break;
        }
        command = (const void *)((const char *)command + command->cmdsize);
    }
    unsigned long size = 0;
    uint8_t *text = getsectiondata(header, "__TEXT", "__text", &size);
    text_lo = (uintptr_t)text;
    text_hi = (uintptr_t)text + size;
}
#else
int sigaction(int sig, const struct sigaction *action, struct sigaction *old) {
    static int (*real)(int, const struct sigaction *, struct sigaction *);
    if (!real) real = (int (*)(int, const struct sigaction *, struct sigaction *))dlsym(RTLD_NEXT, "sigaction");
    if ((sig == SIGSEGV || sig == SIGBUS) && action && action->sa_sigaction != on_fault) {
        if (old) memset(old, 0, sizeof *old);
        return 0;
    }
    return real(sig, action, old);
}

static int first_object(struct dl_phdr_info *info, size_t size, void *data) {
    (void)size;
    (void)data;
    for (int i = 0; i < info->dlpi_phnum; i++) {
        const ElfW(Phdr) *ph = &info->dlpi_phdr[i];
        if (ph->p_type == PT_LOAD && (ph->p_flags & PF_X)) {
            slide = info->dlpi_addr;
            text_lo = info->dlpi_addr + ph->p_vaddr;
            text_hi = text_lo + ph->p_memsz;
            break;
        }
    }
    return 1; /* the executable comes first */
}

static void text_range(void) { dl_iterate_phdr(first_object, NULL); }
#endif

__attribute__((constructor)) static void start(void) {
    const char *path = getenv("X2_TRACE_OUT");
    if (!path) return;
    out_fd = open(path, O_WRONLY | O_CREAT | O_TRUNC | O_CLOEXEC, 0644);
    if (out_fd < 0) {
        fprintf(stderr, "trace: cannot open %s: %s\n", path, strerror(errno));
        exit(70);
    }
    /* Children (subprocesses x2 starts) are not traced. */
    unsetenv("X2_TRACE_OUT");
    page_size = (uintptr_t)sysconf(_SC_PAGESIZE);
    text_range();
    /* Whole pages inside the code; the partial first and last pages stay executable. */
    uintptr_t lo = (text_lo + page_size - 1) & ~(page_size - 1);
    uintptr_t hi = text_hi & ~(page_size - 1);
    struct sigaction action;
    memset(&action, 0, sizeof action);
    action.sa_sigaction = on_fault;
    action.sa_flags = SA_SIGINFO | SA_NODEFER;
    sigaction(SIGSEGV, &action, NULL);
    sigaction(SIGBUS, &action, NULL);
    if (hi > lo && mprotect((void *)lo, hi - lo, PROT_NONE) != 0) {
        fprintf(stderr, "trace: mprotect: %s\n", strerror(errno));
        exit(70);
    }
}
