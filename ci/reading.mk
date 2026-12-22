# What the runner's kernel has for a desktop session. Every line is a reading.
SHELL := /usr/bin/bash
MODULES := uinput evdev vgem vkms fuse overlay hidraw uhid tun drm drm_shmem_helper squashfs veth dummy_hcd g_serial snd-dummy
OPTIONS := CONFIG_(INPUT_UINPUT|INPUT_EVDEV|DRM|DRM_VGEM|DRM_VKMS|FUSE_FS|OVERLAY_FS|OVERLAY_FS_REDIRECT_DIR|USER_NS|HIDRAW|UHID|TUN|MODULE_SIG|MODULE_SIG_FORCE|SECURITY_APPARMOR|SECURITY_LOCKDOWN_LSM|UDMABUF|SQUASHFS|USB_DUMMY_HCD|USB_G_SERIAL|MEMCG|PSI)
export DEBIAN_FRONTEND := noninteractive

all: machine config present extra load devices spaces container
machine:
	uname -a; nproc; free -m; df -h / /mnt /dev/shm /tmp; head -4 /etc/os-release; systemctl --version | head -1; docker --version
	cat /proc/cmdline; cat /sys/kernel/security/lockdown; cat /sys/module/module/parameters/sig_enforce; stat -fc '%T cgroup' /sys/fs/cgroup
	mokutil --sb-state
config:
	ls -la /boot/config-$$(uname -r) /proc/config.gz
	grep -E '^(# )?$(OPTIONS)[= ]' /boot/config-$$(uname -r)
present:
	for m in $(MODULES); do printf '%s: ' $$m; modinfo -F filename $$m 2>&1 | head -1; done
extra:
	sudo apt-get update -qq
	apt-cache policy linux-modules-extra-$$(uname -r) linux-headers-$$(uname -r) | cat
	time sudo apt-get install -qq -y linux-modules-extra-$$(uname -r) 2>&1 | tail -3
	ls -d /lib/modules/*/build
load:
	for m in $(MODULES); do printf '%s: ' $$m; sudo modprobe $$m 2>&1 && echo loaded; done
	sudo dmesg | tail -15
devices:
	ls -la /dev/uinput /dev/input /dev/fuse /dev/kvm /dev/dri /dev/net/tun /dev/udmabuf /dev/snd /dev/uhid; id
	ls -la /dev/hidraw* /dev/ttyS*
spaces:
	sysctl kernel.apparmor_restrict_unprivileged_userns user.max_user_namespaces fs.inotify.max_user_instances fs.inotify.max_user_watches vm.overcommit_memory
	unshare --user --map-root-user --mount id; echo "with the restriction: $$?"
	sudo sysctl -w kernel.apparmor_restrict_unprivileged_userns=0
	unshare --user --map-root-user --mount id; echo "without it: $$?"
	loginctl list-users; systemctl --user is-system-running; cat /proc/pressure/memory
container:
	docker run --privileged --cgroupns=private ubuntu:24.04 sh -c 'mkdir /d && mount -t devtmpfs d /d && ls /d /d/dri /d/input; df -h /dev/shm; cat /proc/self/cgroup; grep " / " /proc/self/mounts'
