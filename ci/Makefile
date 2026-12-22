# Runs kwin-mcp's tests on a standard runner of GitHub. The workspace has the commit in
# source/, and make starts in the workspace:
#
#	make -f source/ci/Makefile machine	machine/: the disk and the kernel for the cases
#	make -f source/ci/Makefile builder	builder.tar.zst: the image that compiles
#	make -f source/ci/Makefile programs	programs.tar.zst and the list `cases`
#	make -f source/ci/Makefile check	clippy and fmt
#	make -f source/ci/Makefile disk		installs qemu and puts the programs on the disk
#	EVENT=push make -f source/ci/Makefile plan	what a run has to do
#	make -f source/ci/Makefile run SHARD=unit	the unit tests
#	make -f source/ci/Makefile run SHARD=1 SHARDS=10	the desktop cases of one job
#	CASES=wallet make -f source/ci/Makefile run SHARD=1 SHARDS=1	those that match
#	make -f source/ci/Makefile summary	summary.md and results.tsv
#
# Each case has a machine of its own, which starts for it and ends with it, so a case
# finds nothing of another one. results-SHARD.tsv gets a line for each, and failed/ has the
# files of those that did not pass. The log of each case stays in ran/.
SHELL := /usr/bin/bash
.SHELLFLAGS := -euo pipefail -c
.PHONY: plan machine builder programs check disk run summary beside
IN_BUILDER = zstd -dc builder.tar.zst | docker load && docker run --user "$$(id -u)" -e HOME=/build -v "$$PWD:/build" -w /build/source builder make -f ci/build.mk

# What a run has to do, as outputs of a job: every case for master and for a batch of
# branches. A pull request gets the unit tests, and of the desktop cases those that a
# line `Cases: PATTERN` of its text names.
plan:
	@named=$$(printf '%s\n' "$$BODY" | tr -d '\r' | sed -n '/^Cases: */{s///p;q}'); \
	if [ "$$EVENT" = push ]; then echo 'asked=.'; echo 'jobs=["unit", 1, 2, 3, 4, 5, 6, 7, 8, 9, 10]'; echo shards=10; \
	else echo "asked=^unit/$${named:+|$$named}"; echo "jobs=[\"unit\"$${named:+, 1}]"; echo shards=1; fi

machine:
	mkdir -p machine root
	truncate -s 14G disk
	mkfs.ext4 -q -E lazy_itable_init=0 disk
	sudo mount -o loop disk root
	docker build --target desktop --output type=tar,dest=- source/ci | sudo tar -x --xattrs --xattrs-include='*' -C root
	sudo install -m 644 source/ci/guest/resolv.conf root/etc/resolv.conf
	echo desktop | sudo tee root/etc/hostname
	printf '127.0.0.1 localhost\n::1 localhost\n127.0.1.1 desktop\n' | sudo tee root/etc/hosts
	echo 6b77696e2d6d63702d63617365000001 | sudo tee root/etc/machine-id
	sudo install -m 644 root/boot/vmlinuz-linux machine/kernel
	sudo install -m 644 root/boot/initramfs-linux.img machine/initramfs
	df -h root
	sudo umount root
	zstd -q -T0 -9 disk -o machine/disk.zst
	ls -la machine

builder:
	docker build --target builder --tag builder source/ci
	docker save builder | zstd -q -T0 -6 -o builder.tar.zst

programs:
	$(IN_BUILDER) programs
	tar -c -C programs . | zstd -q -T0 -3 -o programs.tar.zst
	ls -la programs.tar.zst

check:
	$(IN_BUILDER) check

disk:
	mkdir -p root
	zstd -q -d machine/disk.zst -o disk
	sudo mount -o loop disk root
	zstd -dc programs.tar.zst | sudo tar -x --no-same-owner -C root/build
	sudo chown -R 1000:1000 root/build
	sudo umount root
	truncate -s 4G swap
	mkswap swap
	sudo chmod 666 /dev/kvm
	sudo apt-get update --quiet --quiet
	sudo apt-get install --quiet --quiet --yes --no-install-recommends qemu-system-x86 > /dev/null

# A case is ran/FILE+NAME here: make has a meaning of its own for colons. A unit program
# is unit/NAME, and all of its tests are one case.
# The unit programs have the job SHARD=unit. CASES comes from the environment, so that no
# shell reads the pattern.
mine := $(if $(SHARD),$(shell awk -F'\t' -v shard=$(SHARD) -v shards=$(SHARDS) '$$2 == "" && $$1 ~ ENVIRON["CASES"] { \
	unit = $$1 ~ "^unit/"; if (shard == "unit" ? !unit : unit || ++n % shards != shard % shards) next; \
	gsub(/::/, "+", $$1); print "ran/" $$1 }' cases))
case = $(subst +,::,$(patsubst ran/%,%,$@))
program = $(firstword $(subst ::, ,$(case)))
test = $(patsubst $(program)::%,%,$(filter $(program)::%,$(case)))
# What the machine starts: the whole unit program, or one test of a program.
start = PROGRAM=/build/$(if $(filter unit/%,$(program)),,tests/)$(program)\nWORDS=--nocapture $(if $(test),--include-ignored --test-threads=1 --exact $(test))
# This case fills a small /tmp of its own, which its script makes.
ran/session_lifecycle_e2e+screenshot_at_full_workdir_keeps_desktop_inspection_available: \
	start = PROGRAM=/build/source/tests/screenshot_storage_e2e.sh\nWORDS=/build/target/debug/kwin-mcp /build/tests/session_lifecycle_e2e /var/case/evidence
# What a case gets, and what those of one file need instead.
LIMIT = 360
RAM = 6G
# Two cards without 3D: some cases let KWin hang on one or on all of them, for which a card
# needs sync objects. vgem has none.
GRAPHICS := -device virtio-gpu-pci -device virtio-gpu-pci
MODULES := uinput,fuse
ran/session_one_offs_e2e+mdns_names: KERNEL = systemd.wants=avahi-daemon.service
ran/unit/kwin_mcp: LIMIT = 1200
$(filter ran/memory_pressure_e2e+%,$(mine)): LIMIT = 600
$(filter ran/memory_pressure_e2e+%,$(mine)): RAM = 2432M
.PHONY: $(mine)
run: $(mine)
$(mine):
	@mkdir -p $@
	@printf 'LIMIT=$(LIMIT)\n$(start)\n' > $@/case
	@timeout --kill-after=10 $$(($(LIMIT) + 120)) qemu-system-x86_64 -enable-kvm -cpu host -smp 4 -m $(RAM) -nographic -vga none -no-reboot \
		-kernel machine/kernel -initrd machine/initramfs \
		-append 'root=/dev/vda rw console=ttyS0 quiet systemd.show_status=false mitigations=off panic=-1 modules_load=$(MODULES) $(KERNEL)' \
		-drive file=disk,if=virtio,format=raw,snapshot=on \
		-drive file=swap,if=virtio,format=raw,snapshot=on,throttling.bps-total=200000000 \
		-virtfs local,path=$@,mount_tag=share,security_model=none \
		$(GRAPHICS) -nic user,model=virtio-net-pci,ipv6=off -device virtio-rng-pci > $@/console 2>&1 < /dev/null \
		|| echo "$(case): the machine ended with $$?"
	@touch $@/log $@/result
	@awk -v name='$(case)' -f source/ci/judge.awk $@/result $@/log > $@/line
	@cat $@/line | tee -a results-$(SHARD).tsv
	@grep -q '^ok' $@/line || { mkdir -p $(patsubst ran%,failed%,$(@D)); mv $@ $(patsubst ran%,failed%,$@); }

# The same cases on BESIDE machines at the same time, each in a workspace of its own:
#	CASES=PATTERN make --jobs=2 -f source/ci/Makefile beside BESIDE=2
beside: $(if $(BESIDE),$(addprefix beside-,$(shell seq $(BESIDE))))
beside-%:
	mkdir -p at-$*
	ln -s ../source ../machine ../disk ../swap ../cases at-$*/
	$(MAKE) -C at-$* -f source/ci/Makefile run SHARD=1 SHARDS=1

# summary.md and results.tsv of a run, from what its jobs left. ASKED, COMMIT and CHECK
# come from the environment.
summary:
	cat /dev/null $$(ls results-*.tsv 2> /dev/null) > results.tsv
	bad=0; { awk -v commit="$$COMMIT" -f source/ci/summary.awk cases $$(ls master.tsv 2> /dev/null) results.tsv || bad=$$?; \
		echo; echo "clippy and fmt: $$CHECK"; } > summary.md; exit $$bad
