// The job that needs the RAM an idle desktop is holding (#1066): fills MIB of
// memory at MIB_PER_SECOND with data that does not compress, says "held", and
// keeps using all of it until its standard input closes. With "all" for MIB it
// takes RAM and swap until less than 4% of each is free, and more whenever some
// comes free again by itself; once a whole desktop's worth does, it leaves that.
//
// usage: memory_load MIB|all MIB_PER_SECOND

#include <poll.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <time.h>

#define MIB ((size_t)1 << 20)
#define PAGE 4096

static double now(void)
{
	struct timespec at;
	clock_gettime(CLOCK_MONOTONIC, &at);
	return (double)at.tv_sec + (double)at.tv_nsec / 1e9;
}

static int closed(int milliseconds)
{
	struct pollfd input = {.fd = 0, .events = POLLIN};
	return poll(&input, 1, milliseconds) > 0;
}

static long meminfo_kib(const char *name)
{
	char line[128];
	long kib = 0;
	FILE *info = fopen("/proc/meminfo", "re");
	while (info && fgets(line, sizeof line, info))
		if (!strncmp(line, name, strlen(name)))
			kib = atol(line + strlen(name));
	if (info)
		fclose(info);
	return kib;
}

static void fill(uint64_t *memory, size_t block)
{
	static uint64_t word = 88172645463325252ull;
	memory += block * (MIB / sizeof *memory);
	for (size_t i = 0; i < MIB / sizeof *memory; i++) {
		word ^= word << 13;
		word ^= word >> 7;
		word ^= word << 17;
		memory[i] = word;
	}
}

static int exhaust(uint64_t *memory, size_t most, double rate)
{
	long ram = meminfo_kib("MemTotal:"), swap = meminfo_kib("SwapTotal:");
	size_t taken = 0;
	int held = 0, left = 0;
	while (!closed(left ? 200 : (int)(4000 / rate))) {
		long available = meminfo_kib("MemAvailable:"), free_swap = meminfo_kib("SwapFree:");
		left = left || (held && available * 100 >= ram * 8);
		if (left)
			continue;
		if (available * 100 >= ram * 4 || free_swap * 100 >= swap * 4) {
			for (int i = 0; i < 4 && taken < most; i++)
				fill(memory, taken++);
		} else if (!held) {
			held = 1;
			printf("held %zu\n", taken);
			fflush(stdout);
		}
	}
	return 0;
}

int main(int argc, char **argv)
{
	int all = argc == 3 && !strcmp(argv[1], "all");
	size_t mib = all ? (size_t)(meminfo_kib("MemTotal:") + meminfo_kib("SwapTotal:")) >> 10
		: argc == 3 ? strtoul(argv[1], NULL, 10) : 0;
	double rate = argc == 3 ? strtod(argv[2], NULL) : 0;
	if (!mib || rate <= 0)
		return 2;
	uint64_t *memory = mmap(NULL, mib * MIB, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS | MAP_NORESERVE, -1, 0);
	if (memory == MAP_FAILED)
		return 1;
	madvise(memory, mib * MIB, MADV_NOHUGEPAGE);
	if (all)
		return exhaust(memory, mib, rate);
	double start = now();
	for (size_t done = 0; done < mib; done++) {
		fill(memory, done);
		double ahead = (double)(done + 1) / rate - (now() - start);
		if (closed(ahead > 0 ? (int)(ahead * 1000) : 0))
			return 0;
	}
	printf("held %.1f\n", now() - start);
	fflush(stdout);
	while (!closed(200))
		for (size_t offset = 0; offset < mib * MIB; offset += PAGE)
			memory[offset / sizeof *memory]++;
	return 0;
}
