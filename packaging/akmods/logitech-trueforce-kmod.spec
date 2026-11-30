# logitech-trueforce kmod/akmod spec for Fedora atomic distros
# (Bazzite, Silverblue, Kinoite) where DKMS does not work (the immutable
# layout makes /var/lib/dkms read-only during the rpm-ostree transaction).
#
# ############################################################################
# ##  VERIFIED on Fedora Silverblue 44 (kernel 7.1.3-200.fc44): builds in a ##
# ##  toolbox, layers with `rpm-ostree install`, and after reboot the       ##
# ##  module loads (modprobe hid-logitech-dd) and registers the logitech-dd ##
# ##  driver with the 3 wheel modaliases. A wheel physically binding was    ##
# ##  not tested in the VM (none attached), but that path is proven on bare ##
# ##  metal. Full user steps: the project wiki (Installation).                      ##
# ##  NOTE: a static kmod does NOT auto-rebuild on kernel updates - rebuild ##
# ##  and re-layer after each kernel bump (or publish an akmod/COPR).       ##
# ############################################################################
#
# Modeled on the RPM Fusion kmodtool convention. Builds the same scoped
# module the DKMS package does: hid-logitech-dd.ko, from mainline/ via the
# repo Kbuild (which renames the object to hid-logitech-dd and trims the
# id_table to the direct-drive wheel PIDs).

%global kmod_name       logitech-trueforce
%global upstream_ver    0.16.0
# Out-of-tree kmod: no separate debug/debugsource package.
%global debug_package %{nil}

Name:           %{kmod_name}-kmod
Version:        %{upstream_ver}
Release:        1%{?dist}
Summary:        Kernel module for Logitech racing wheels (RS50, G PRO, G923)
License:        GPL-2.0-only
URL:            https://github.com/mescon/logitech-trueforce-linux-driver
Source0:        %{url}/archive/refs/tags/v%{upstream_ver}.tar.gz#/%{name}-%{upstream_ver}.tar.gz

BuildRequires:  kmodtool
# Only what the akmods package itself installs on a user's machine: every
# line here is checked there on each rebuild, and nothing pulls in a
# package that is merely listed. kernel-rpm-macros was listed and never
# used, so a stock Fedora refused to build the module (issue #154).
BuildRequires:  gcc, make

# The userspace half's build dependencies, and ONLY when that half is
# being built.
#
# `kernels` is defined exactly when somebody wants a kernel module for a
# named kernel: the toolbox path, and, more importantly, the akmods
# service rebuilding on a user's machine after a kernel update. Requiring
# a Rust toolchain and fontconfig's headers there asked every Fedora user
# to install a compiler to get a driver rebuilt, and if they had not, the
# rebuild failed outright with four unmet dependencies (issue #71).
#
# Nothing in the kernel module needs any of this: it is C, built by the
# kernel's own build system.
%if %{undefined kernels}
BuildRequires:  cargo, rust
# logi-wheel-gui's yeslogic-fontconfig-sys dependency links fontconfig/freetype
# at build time (build.rs calls pkg_config::find_library, no dlopen), so the
# devel package and pkg-config must be present or `cargo build` panics and
# aborts the whole %build. pkgconfig(fontconfig) pulls both on Fedora.
BuildRequires:  pkgconfig(fontconfig)
%endif

# Two build modes from one spec, selected by whether `kernels` is defined:
#   * kernels defined      -> compile per-kernel kmod-%%{kmod_name}-<kver>
#     packages for exactly those kernels. This is the toolbox / atomic
#     static-kmod path (see the wiki's Installation page); it needs
#     kernel-devel for each listed kernel but no RPM Fusion buildsys.
#   * kernels NOT defined   -> emit the akmod-%%{kmod_name} package only. It
#     embeds the SRPM and rebuilds on the user's machine via the akmods
#     service, so it needs no kernel-devel at build time. This is the COPR
#     path: one build serves every kernel the user ever runs.
%{expand:%(kmodtool --target %{_target_cpu} --kmodname %{kmod_name} %{?kernels:--for-kernels "%{?kernels}"} %{!?kernels:--akmod} 2>/dev/null)}

%description
Out-of-tree kernel module (hid-logitech-dd) for Logitech direct-drive
racing wheels: force feedback, TrueForce texture routing, and G Hub-
equivalent settings via sysfs. Scoped to the direct-drive wheel USB IDs
(RS50 c276, G PRO c272/c268); it coexists with the in-tree
hid-logitech-hidpp, which continues to serve every other Logitech device.

# Kernel-independent shared files (both udev rules) go in a noarch -common
# package - the kmod-%%{kmod_name}-<kver> subpackages that kmodtool
# generates only carry the .ko. kmodtool wires each generated
# kmod-%%{kmod_name}-<kver> package to Require this -kmod-common package.
%package -n %{kmod_name}-kmod-common
Summary:        udev rules for the %{kmod_name} kernel module
BuildArch:      noarch
# The pre-split -tools package shipped everything; recommending logi-wheel
# keeps "install the driver, get the ecosystem" while still allowing a
# lean module-only install.
Recommends:     logi-wheel
# Switches an Xbox edition (G923 c26d, RS50 c275) into PC mode (c26e, c276) on plug-in;
# the udev rule that runs it is a no-op without the binary present.
Recommends:     usb_modeswitch

%description -n %{kmod_name}-kmod-common
udev rules granting the "input" group read/write access to the wheel's
wheel_* sysfs attributes and hidraw nodes (so settings do not need root)
and to /dev/uhid (which logi-ffb needs to create its virtual
force-feedback device).

%post -n %{kmod_name}-kmod-common
%{_bindir}/logi-wheel-initramfs >/dev/null 2>&1 || :
# udev rules only reach devices that appear after they load: reload and
# re-trigger so /dev/uhid and an already-plugged wheel pick them up now
# rather than at the next reboot (#105). Never fatal.
if command -v udevadm >/dev/null 2>&1; then
    modprobe uhid >/dev/null 2>&1 || :
    udevadm control --reload >/dev/null 2>&1 || :
    udevadm trigger --subsystem-match=misc --subsystem-match=hidraw --subsystem-match=input >/dev/null 2>&1 || :
fi

%files -n %{kmod_name}-kmod-common
%{_bindir}/logi-wheel-initramfs
%{_prefix}/lib/udev/rules.d/70-logitech-trueforce.rules
%{_prefix}/lib/udev/rules.d/71-logi-ffb-uhid.rules
%{_prefix}/lib/modules-load.d/logitech-trueforce.conf
%{_prefix}/lib/udev/rules.d/72-logitech-g923-rebind.rules
%{_prefix}/lib/udev/rules.d/73-logitech-xbox-modeswitch.rules
%config(noreplace) %{_sysconfdir}/modprobe.d/hid-logitech-dd.conf

# Userspace companions are ordinary compiled binaries (arch-specific, not
# tied to a kernel version), so they get their own subpackages rather than
# joining the noarch -common package or the per-kernel kmod packages.
# logi-wheel is the complete headless install: driver <- logi-wheel <-
# logi-wheel-gui.
# Userspace packages: only when the kernel module is not the whole job
# (see the BuildRequires note above).
%if %{undefined kernels}
%package -n logi-wheel
Summary:        Terminal tools for the %{kmod_name} racing wheel driver
License:        GPL-2.0-only
BuildRequires:  cargo, rust
Requires:       %{kmod_name}-kmod-common
# The shim installer edits the wine prefix registry with python3.
Recommends:     python3
# Renamed from logi-dd (0.20.0): "dd" meant direct-drive, but the app
# configures every supported wheel, including the gear-driven G923. These
# move an existing logi-dd install onto this package automatically.
Provides:       logi-dd = %{version}-%{release}
Obsoletes:      logi-dd < %{version}-%{release}

%description -n logi-wheel
The complete headless toolset for the Logitech direct-drive wheel driver:
logi-wheel, a terminal settings UI, logi-ffb, a DirectInput force-feedback
proxy, logi-tf-sim, a simulated-TrueForce daemon driven by game telemetry,
and logi-shim, the TrueForce SDK shim installer for
Proton prefixes.

%files -n logi-wheel
%{_bindir}/logi-wheel
%{_bindir}/logi-dd
%{_bindir}/logi-ffb
%{_bindir}/logi-tf-sim
%{_bindir}/logi-shim
%dir %{_datadir}/logitech-trueforce
%{_datadir}/logitech-trueforce/tf-range-proxy.dll
%{_datadir}/logitech-trueforce/liblogi_tf_scs.so
%{_datadir}/logitech-trueforce/logi-tf-relay.exe
%{_datadir}/logitech-trueforce/tf-init.bin
%{_datadir}/logitech-trueforce/dinput8-escape.dll
%{_bindir}/logi-rpm-bridge
%{_bindir}/logi-wheel-modeswitch
%{_bindir}/logi-rebind-wheel
%{_bindir}/logi-launch
%{_bindir}/logitech-trueforce-install-shim

%package -n logi-wheel-gui
Summary:        Graphical settings app for the %{kmod_name} racing wheel driver
License:        GPL-3.0-or-later
Requires:       logi-wheel
# Renamed from logi-dd-gui (0.20.0); see logi-wheel's subpackage for why.
Provides:       logi-dd-gui = %{version}-%{release}
Obsoletes:      logi-dd-gui < %{version}-%{release}
# Owns the hicolor icon directories the GUI's launcher icon lands in.
Requires:       hicolor-icon-theme
# logi-wheel-gui (Slint GUI) runtime stack: windowing (Wayland/X11), input
# (xkbcommon), and GL/EGL rendering. Derived from `ldd`/`strings` on the
# built binary; Slint dlopen's the wayland/X11/GL bits at runtime rather
# than linking them, so ldd alone would miss them. Fedora tracks current
# Rust, so logi-wheel-gui's MSRV (1.92, from Slint 1.17.1) always builds here;
# no version guard needed (contrast packaging/debian/rules).
# Fedora has no binary package called "wayland" - that is the SOURCE
# package name. The runtime libraries ship as libwayland-client /
# libwayland-cursor / libwayland-egl, so "Requires: wayland" made the
# package uninstallable with "nothing provides wayland" (issue #27).
# packaging/debian/control had this right all along.
Requires:       libwayland-client
Requires:       libwayland-cursor
Requires:       libwayland-egl
Requires:       libxkbcommon
Requires:       libxkbcommon-x11
Requires:       libX11
Requires:       libX11-xcb
Requires:       libxcb
Requires:       libXcursor
Requires:       libXi
Requires:       libXrender
Requires:       mesa-libEGL
Requires:       mesa-libGL
Requires:       fontconfig
Requires:       freetype

%description -n logi-wheel-gui
logi-wheel-gui, a graphical settings app (GPL-3.0-or-later, with a desktop
menu entry) for the Logitech direct-drive wheel driver: wheel settings,
LIGHTSYNC, response curves, game-helper setup pages, and a test section.

%files -n logi-wheel-gui
%{_bindir}/logi-wheel-gui
%{_bindir}/logi-dd-gui
%{_datadir}/applications/logi-wheel-gui.desktop
%{_datadir}/icons/hicolor/scalable/apps/logi-wheel-gui.svg

%endif
%prep
%setup -q -n logitech-trueforce-linux-driver-%{upstream_ver}
# One build tree per target kernel (kmodtool convention).
for kver in %{?kernel_versions}; do
    cp -a mainline _kmod_build_${kver%%___*}
    echo "v%{upstream_ver}" > _kmod_build_${kver%%___*}/.git_hash
done

%build
for kver in %{?kernel_versions}; do
    make -C "${kver##*___}" M="$PWD/_kmod_build_${kver%%___*}" modules
done
%if %{undefined kernels}
# Userspace companions: not kernel-specific, and skipped entirely when a
# named kernel is being built for, which is the akmods rebuild on a user's
# machine (issue #71). This also builds logi-wheel-gui
# (the Slint GUI): Fedora's rustc is always new enough for its MSRV, so
# unlike packaging/debian/rules no version guard is needed here.
# cargo fetches crate dependencies over the network at build time (nothing
# is vendored); enable networking for the COPR project or the build.
cargo build --release --manifest-path userspace/logi-wheel/Cargo.toml
# logi-rpm-bridge: the small C bridge that feeds relayed game RPM to the
# driver's kernel texture merge; logi-launch starts and stops it around a
# game session.
gcc %{optflags} -o tools/logi-rpm-bridge tools/logi-rpm-bridge.c
%endif

%install
for kver in %{?kernel_versions}; do
    install -D -m 0644 _kmod_build_${kver%%___*}/hid-logitech-dd.ko \
        "%{buildroot}%{kmodinstdir_prefix}/${kver%%___*}/%{kmodinstdir_postfix}/hid-logitech-dd.ko"
done
%{?akmod_install}

# Shared, kernel-independent bits (all udev rules + the modprobe.d config)
# ship in -kmod-common.
install -D -m 0644 udev/70-logitech-trueforce.rules \
    "%{buildroot}%{_prefix}/lib/udev/rules.d/70-logitech-trueforce.rules"
install -D -m 0644 udev/71-logi-ffb-uhid.rules \
    "%{buildroot}%{_prefix}/lib/udev/rules.d/71-logi-ffb-uhid.rules"
# Load uhid at boot: the static /dev/uhid node is root-only until the
# module loads and the rule above fires (#105).
install -D -m 0644 packaging/modules-load.d/logitech-trueforce.conf \
    %{buildroot}%{_prefix}/lib/modules-load.d/logitech-trueforce.conf
install -D -m 0644 udev/72-logitech-g923-rebind.rules \
    "%{buildroot}%{_prefix}/lib/udev/rules.d/72-logitech-g923-rebind.rules"
# Lists hid-logitech-dd for dracut so the module registers before the
# in-tree driver can claim a G923 at boot (#90). akmods builds the module
# on the next boot, so the %%post run only writes the line; dracut picks
# the module up on the following kernel update or a --force run.
install -D -m 0755 tools/initramfs-refresh.sh \
    "%{buildroot}%{_bindir}/logi-wheel-initramfs"
# Xbox editions (G923 c26d, RS50 c275) boot-mode switch: needs usb_modeswitch
# (Recommends above), a no-op without it.
install -D -m 0644 udev/73-logitech-xbox-modeswitch.rules \
    "%{buildroot}%{_prefix}/lib/udev/rules.d/73-logitech-xbox-modeswitch.rules"
install -D -m 0644 packaging/modprobe.d/hid-logitech-dd.conf \
    "%{buildroot}%{_sysconfdir}/modprobe.d/hid-logitech-dd.conf"

# Everything below belongs to the userspace packages, which are not built
# when a named kernel is the job (issue #71).
%if %{undefined kernels}
# Headless toolset (the logi-wheel package).
install -D -m 0755 userspace/logi-wheel/target/release/logi-wheel \
    "%{buildroot}%{_bindir}/logi-wheel"
install -D -m 0755 userspace/logi-wheel/target/release/logi-ffb \
    "%{buildroot}%{_bindir}/logi-ffb"
install -D -m 0755 userspace/logi-wheel/target/release/logi-tf-sim \
    "%{buildroot}%{_bindir}/logi-tf-sim"
# Transitional symlink: scripts and habits built around the old logi-dd
# binary name keep working.
ln -s logi-wheel "%{buildroot}%{_bindir}/logi-dd"
# TrueForce-in-Proton shim installer (no-op without the proprietary SDK
# DLLs; resolves the SDK dir via --sdk-dir / $LOGITECH_TRUEFORCE_SDK_DIR /
# ~/.local/share/logitech-trueforce/sdk).
install -D -m 0755 tools/install-tf-shim.sh \
    "%{buildroot}%{_bindir}/logi-shim"
# The rotation proxy that installer stages with --range-proxy. Prebuilt: it
# is a Windows DLL and its users run Linux without a cross-compiler.
install -D -m 0644 tools/tf-range-proxy.dll \
    "%{buildroot}%{_datadir}/logitech-trueforce/tf-range-proxy.dll"
# The dinput8 escape proxy logi-launch stages into an SDK game's own
# directory: it answers the SDK's range getters and relays the game's RPM
# telemetry for the kernel texture merge. Prebuilt, same reason.
install -D -m 0644 tools/dinput8-escape.dll \
    "%{buildroot}%{_datadir}/logitech-trueforce/dinput8-escape.dll"
# The RPM feed for the kernel texture merge; logi-launch starts and stops
# it around a game session.
install -D -m 0755 tools/logi-rpm-bridge \
    "%{buildroot}%{_bindir}/logi-rpm-bridge"
install -D -m 0644 userspace/logi-wheel/target/release/liblogi_tf_scs.so \
    "%{buildroot}%{_datadir}/logitech-trueforce/liblogi_tf_scs.so"
# A Windows executable: it runs inside the game's Proton prefix.
# Prebuilt because no distro builder ships a Rust Windows target.
install -D -m 0644 tools/logi-tf-relay.exe \
    "%{buildroot}%{_datadir}/logitech-trueforce/logi-tf-relay.exe"
# The recorded TrueForce init burst logi-launch replays when LOGI_TF_REARM
# is set. Without it that recovery path silently cannot work here alone.
install -D -m 0644 tools/tf-init.bin \
    "%{buildroot}%{_datadir}/logitech-trueforce/tf-init.bin"
# G923 Xbox mode-switch helper, dispatched by udev rule 73.
install -D -m 0755 tools/xbox-modeswitch.sh \
    "%{buildroot}%{_bindir}/logi-wheel-modeswitch"
# Rebinds a wheel that another driver claimed, which the settings apps'
# diagnostics offer as a fix. Kept as a script rather than a command in the
# app because a wheel presents several HID interfaces and all of them have
# to be moved.
install -D -m 0755 tools/rebind-wheel.sh \
    "%{buildroot}%{_bindir}/logi-rebind-wheel"
# Steam launch-options wrapper: starts an in-prefix Windows helper
# (logi-tf-relay, or a telemetry bridge) after the game is up. Useless
# unless it is on PATH, because the whole point is that a user types
# `logi-launch %command%` and nothing else.
install -D -m 0755 tools/logi-launch.sh \
    "%{buildroot}%{_bindir}/logi-launch"
# Transitional symlink for the pre-v0.22.0 name.
ln -s logi-shim "%{buildroot}%{_bindir}/logitech-trueforce-install-shim"

# The GUI + its desktop integration (the logi-wheel-gui package).
install -D -m 0755 userspace/logi-wheel/target/release/logi-wheel-gui \
    "%{buildroot}%{_bindir}/logi-wheel-gui"
install -D -m 0644 desktop/logi-wheel-gui.desktop \
    "%{buildroot}%{_datadir}/applications/logi-wheel-gui.desktop"
install -D -m 0644 desktop/logi-wheel-gui.svg \
    "%{buildroot}%{_datadir}/icons/hicolor/scalable/apps/logi-wheel-gui.svg"
# Transitional symlink: scripts and habits built around the old
# logi-dd-gui binary name keep working.
ln -s logi-wheel-gui "%{buildroot}%{_bindir}/logi-dd-gui"
%endif


%changelog
* Sun Jul 26 2026 mescon <5875228+mescon@users.noreply.github.com> - 0.20.0-1
- Renamed the settings subpackages: logi-dd -> logi-wheel, logi-dd-gui ->
  logi-wheel-gui ("dd" meant direct-drive, but the app now also covers the
  gear-driven G923). Provides/Obsoletes on the old names move existing
  installs over automatically.

* Sat Jul 18 2026 mescon <5875228+mescon@users.noreply.github.com> - 0.15.0-1
- Ship the userspace ecosystem as layered subpackages: logi-dd (settings
  TUI, logi-ffb DirectInput force-feedback proxy, logi-tf-sim
  simulated-TrueForce daemon, and the TrueForce SDK shim installer;
  requires the driver's -kmod-common, which now carries both udev rules)
  and logi-dd-gui (graphical settings app, GPL-3.0-or-later, with desktop
  entry, icon, and the GUI's windowing/rendering runtime dependencies;
  requires logi-dd). Built from the userspace/logi-dd Rust workspace.

* Thu Jul 09 2026 mescon <5875228+mescon@users.noreply.github.com> - 0.12.1-1
- kmod package for atomic distros (Bazzite/Silverblue/Kinoite). Verified on
  Fedora Silverblue 44: builds in a toolbox, layers with rpm-ostree, and the
  module loads on the running kernel.
