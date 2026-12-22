// Stands in for a host memory watchdog (#1066): SIGKILLs every kwin-mcp server
// and every process in a kwin-mcp session scope as soon as tasks have waited on
// memory for a full second inside a 2 s window. It never asks whether a session
// is idle. Runs as root, because only privileged PSI triggers are checked more
// than once per 2 s window, and until its standard input closes, because the test
// that starts it cannot signal it.
//
// usage: stall_watchdog LOG

#define _GNU_SOURCE
#include <ctype.h>
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <unistd.h>

#define TRIGGER "some 1000000 2000000"

static int slurp(int pid, const char *name, char *buf, size_t len)
{
	char path[300];
	snprintf(path, sizeof path, "/proc/%d/%s", pid, name);
	int fd = open(path, O_RDONLY | O_CLOEXEC);
	if (fd < 0)
		return -1;
	ssize_t n = read(fd, buf, len - 1);
	close(fd);
	if (n < 0)
		return -1;
	buf[n] = '\0';
	return 0;
}

static int targeted(int pid)
{
	char comm[64], group[4096];
	if (slurp(pid, "comm", comm, sizeof comm) == 0 && !strcmp(comm, "kwin-mcp\n"))
		return 1;
	return slurp(pid, "cgroup", group, sizeof group) == 0 && strstr(group, "/kwin-mcp-") != NULL;
}

static int sweep(void)
{
	int killed = 0;
	DIR *proc = opendir("/proc");
	if (!proc)
		return 0;
	for (struct dirent *entry; (entry = readdir(proc));) {
		if (!isdigit((unsigned char)entry->d_name[0]))
			continue;
		int pid = atoi(entry->d_name);
		if (pid > 1 && pid != getpid() && targeted(pid) && kill(pid, SIGKILL) == 0)
			killed++;
	}
	closedir(proc);
	return killed;
}

int main(int argc, char **argv)
{
	FILE *log = argc == 2 ? fopen(argv[1], "we") : NULL;
	if (!log)
		return 2;
	setvbuf(log, NULL, _IOLBF, 0);
	mlockall(MCL_CURRENT | MCL_FUTURE);
	int fd = open("/proc/pressure/memory", O_RDWR | O_NONBLOCK | O_CLOEXEC);
	if (fd < 0 || write(fd, TRIGGER, sizeof TRIGGER) < 0) {
		fprintf(log, "trigger: %s\n", strerror(errno));
		return 1;
	}
	fprintf(log, "armed\n");
	struct pollfd wait[] = {{.fd = fd, .events = POLLPRI}, {.fd = STDIN_FILENO, .events = POLLIN}};
	for (;;) {
		if (poll(wait, 2, -1) < 0) {
			if (errno == EINTR)
				continue;
			return 1;
		}
		if (wait[1].revents)
			return 0;
		if (wait[0].revents & POLLERR)
			return 1;
		if (wait[0].revents & POLLPRI)
			fprintf(log, "stall: killed %d processes\n", sweep());
	}
}
