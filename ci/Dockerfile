# The two systems of the tests, both Arch Linux as it was on one day, so that a program
# built in the first runs in the second.
#
#	builder	compiles kwin-mcp and its tests
#	desktop	the files of the virtual machine in which each case runs
#
# The archive stalls at times, and pacman keeps what it has, so it is asked again.
FROM archlinux/archlinux:base-devel-20261122.0.629676 AS builder
RUN echo 'Server = https://archive.archlinux.org/repos/2026/11/22/$repo/os/$arch' > /etc/pacman.d/mirrorlist
RUN for try in 1 2 3 4 5; do \
		pacman -Syyuu --noconfirm --needed git clang cmake pkgconf pipewire libpipewire wayland libxkbcommon dbus rustup jq librsvg \
		&& exit 0; done; exit 1
RUN rm -rf /var/cache/pacman/pkg
ENV RUSTUP_HOME=/opt/rustup RUSTUP_TOOLCHAIN=nightly-2026-08-12
RUN CARGO_HOME=/tmp/cargo rustup toolchain install nightly-2026-08-12 --profile minimal -c rustfmt -c clippy

FROM archlinux/archlinux:base-20261122.0.629676 AS desktop
RUN echo 'Server = https://archive.archlinux.org/repos/2026/11/22/$repo/os/$arch' > /etc/pacman.d/mirrorlist
COPY guest/initramfs.conf /etc/mkinitcpio.conf.d/guest.conf
# The first two lines are the machine and the needs of a session itself, the others are
# what the cases start. One of them compiles kwin-mcp, with the toolchain of the builder.
RUN for try in 1 2 3 4 5; do \
		pacman -Syyuu --noconfirm --needed linux mkinitcpio dbus-broker-units sudo iproute2 \
			kwin xorg-xwayland pipewire wireplumber xdg-dbus-proxy bubblewrap passt mesa vulkan-swrast at-spi2-core fuse3 libei \
			konsole kdialog kate gwenview plasma-systemmonitor spectacle xterm electron wl-clipboard ttf-dejavu ttf-liberation \
			gcc pkgconf gtk3 nss alsa-lib libcups xdg-utils xorg-server-xvfb gnome-keyring libsecret kwallet \
			sqlite jq python ruby curl openssh sshfs squashfs-tools squashfuse avahi nss-mdns libfido2 \
			git clang cmake rustup librsvg \
		&& exit 0; done; exit 1
RUN rm -rf /var/cache/pacman/pkg
# Google keeps a version for some months only. When this one is gone, a newer one takes
# its place here.
ADD https://dl.google.com/linux/chrome/deb/pool/main/g/google-chrome-stable/google-chrome-stable_152.0.7977.64-1_amd64.deb /tmp/chrome.deb
RUN cd /tmp && bsdtar -xf chrome.deb data.tar.xz && tar -xf data.tar.xz -C / ./opt ./usr/bin ./usr/share \
	&& rm chrome.deb data.tar.xz && ln -sf /opt/google/chrome/google-chrome /usr/bin/google-chrome-stable
# Edge lies beside the browsers that a session finds by itself: one case starts it.
ADD https://packages.microsoft.com/repos/edge/pool/main/m/microsoft-edge-stable/microsoft-edge-stable_159.0.4402.72-1_amd64.deb /tmp/edge.deb
RUN mkdir /opt/edge && cd /tmp && bsdtar -xf edge.deb data.tar.xz && tar -xf data.tar.xz -C /opt/edge ./opt && rm edge.deb data.tar.xz
ADD --checksum=sha256:2079cc1d492b6e83e04def4d9376e34fcb36a4e3bdc637c8c2ee6fa547ce90ff https://github.com/jinliu/kdotool/releases/download/v0.3.0/kdotool-0.3.0-x86_64-unknown-linux-gnu.tar.gz /tmp/kdotool.tar.gz
# kdotool works only where this variable names the version of Plasma.
RUN tar -xf /tmp/kdotool.tar.gz -C /usr/local/lib kdotool && rm /tmp/kdotool.tar.gz \
	&& printf '#!/bin/sh\nKDE_SESSION_VERSION=6 exec /usr/local/lib/kdotool "$@"\n' > /usr/local/bin/kdotool && chmod 755 /usr/local/bin/kdotool
COPY --from=builder /opt/rustup /opt/rustup
COPY guest/fstab guest/locale.conf /etc/
COPY guest/uinput.rules /etc/udev/rules.d/60-uinput.rules
COPY guest/any.network /etc/systemd/network/
COPY guest/case.service /etc/systemd/system/
COPY guest/compositor.service guest/filtered-bus.service guest/desktop-case.service /etc/systemd/user/
COPY --chmod=440 guest/sudoers /etc/sudoers.d/tester
RUN useradd --create-home --uid 1000 --groups input,video,render tester \
	&& mkdir -p /share /build /var/lib/systemd/linger && touch /var/lib/systemd/linger/tester \
	&& systemctl enable case.service systemd-networkd.service avahi-daemon.service \
	&& systemctl mask systemd-firstboot.service getty.target systemd-homed.service systemd-userdbd.socket \
	&& sed -i "s/^hosts: /hosts: files mdns_minimal [NOTFOUND=return] /" /etc/nsswitch.conf \
	&& cp /usr/lib/modules/*/vmlinuz /boot/vmlinuz-linux && ls -la /boot

FROM builder AS verify
COPY . /build/source
WORKDIR /build/source
ENV RUSTUP_HOME=/opt/rustup RUSTUP_TOOLCHAIN=nightly-2026-08-12
ENV CARGO_TERM_COLOR=never CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_DEV_OPT_LEVEL=1
RUN cargo fmt --all -- --check \
	&& cargo clippy --locked --all-targets \
	&& cargo test --locked --lib \
	&& cargo test --locked --bin kwin-mcp tool_schema_tests \
	&& cargo build --release --locked
CMD ["sh", "-c", "mkdir -p /out && cp target/release/kwin-mcp /out/kwin-mcp && printf '%s\\n' '{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"2025-03-26\",\"capabilities\":{},\"clientInfo\":{\"name\":\"schema-check\",\"version\":\"1\"}}}' '{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}' '{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/list\",\"params\":{}}' | target/release/kwin-mcp > /out/transcript.jsonl && jq -c 'select(.id == 2)' /out/transcript.jsonl > /out/tools.json"]
