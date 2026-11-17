/* Test-only realtime clock for the pinned GNU find executable. Filesystem
   timestamps and monotonic clocks remain real. LD_PRELOAD would also freeze
   GNU's -exec children, so clear it after this library is mapped: GNU keeps
   its clock, while subsequent execs use the real one. Never load into ferret. */
#define _GNU_SOURCE
#include <dlfcn.h>
#include <stdlib.h>
#include <sys/time.h>
#include <time.h>

__attribute__((constructor)) static void isolate_clock(void) {
    if (unsetenv("LD_PRELOAD") != 0)
        abort();
}

static time_t frozen_seconds(void) {
    const char *value = getenv("FERRET_TEST_FIND_NOW");
    char *end;
    if (!value || !*value)
        abort();
    long long seconds = strtoll(value, &end, 10);
    if (*end || seconds < 0)
        abort();
    return (time_t)seconds;
}

int clock_gettime(clockid_t clock, struct timespec *stamp) {
    if (clock == CLOCK_REALTIME) {
        stamp->tv_sec = frozen_seconds();
        stamp->tv_nsec = 0;
        return 0;
    }
    int (*real_clock)(clockid_t, struct timespec *) = dlsym(RTLD_NEXT, "clock_gettime");
    if (!real_clock)
        abort();
    return real_clock(clock, stamp);
}

time_t time(time_t *stamp) {
    time_t seconds = frozen_seconds();
    if (stamp)
        *stamp = seconds;
    return seconds;
}

int gettimeofday(struct timeval *stamp, void *zone) {
    (void)zone;
    stamp->tv_sec = frozen_seconds();
    stamp->tv_usec = 0;
    return 0;
}
