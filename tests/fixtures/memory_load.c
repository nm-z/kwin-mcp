// The job that needs the RAM an idle desktop is holding (#1066): fills MIB of
// memory at MIB_PER_SECOND with data that does not compress, says "held", and
// keeps using all of it until its standard input closes.
//
// usage: memory_load MIB MIB_PER_SECOND

#include <poll.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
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

int main(int argc, char **argv)
{
	size_t mib = argc == 3 ? strtoul(argv[1], NULL, 10) : 0;
	double rate = argc == 3 ? strtod(argv[2], NULL) : 0;
	if (!mib || rate <= 0)
		return 2;
	uint64_t *memory = mmap(NULL, mib * MIB, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
	if (memory == MAP_FAILED)
		return 1;
	madvise(memory, mib * MIB, MADV_NOHUGEPAGE);
	uint64_t word = 88172645463325252ull;
	double start = now();
	for (size_t done = 0; done < mib; done++) {
		uint64_t *block = memory + done * (MIB / sizeof *memory);
		for (size_t i = 0; i < MIB / sizeof *memory; i++) {
			word ^= word << 13;
			word ^= word >> 7;
			word ^= word << 17;
			block[i] = word;
		}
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
