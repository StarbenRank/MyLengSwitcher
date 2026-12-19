%{!?_userunitdir:%global _userunitdir %{_prefix}/lib/systemd/user}
%global debug_package %{nil}

Name:           myswitcher
Version:        0.1.0
Release:        1%{?dist}
Summary:        Offline keyboard layout auto-switcher for Linux

License:        MIT AND CC-BY-SA-4.0 AND CC-BY-2.5
URL:            https://github.com/StarbenRank/MyLengSwitcher
Source0:        %{name}-%{version}.tar.gz

BuildRequires:  cargo, rustc, gtk3-devel, libappindicator-gtk3-devel, libxdo-devel
Requires:       gtk3, libappindicator-gtk3
Recommends:     xclip, wl-clipboard

%description
MySwitcher is an intelligent keyboard layout switcher for Linux
that automatically corrects text typed in the wrong layout.
Supports X11, Wayland (KDE, GNOME, Sway, Hyprland), and evdev.

%prep
%autosetup

%build
cargo build --release --workspace

%install
install -D -m 755 target/release/myswitcherd %{buildroot}%{_bindir}/myswitcherd
install -D -m 755 target/release/myswitcher %{buildroot}%{_bindir}/myswitcher
install -D -m 755 target/release/myswitcher-gui %{buildroot}%{_bindir}/myswitcher-gui
install -D -m 644 assets/myswitcher.desktop %{buildroot}%{_datadir}/applications/myswitcher.desktop
install -D -m 644 assets/icon.svg %{buildroot}%{_datadir}/icons/hicolor/scalable/apps/myswitcher.svg
install -D -m 644 systemd/myswitcherd.service %{buildroot}%{_userunitdir}/myswitcherd.service
install -D -m 644 systemd/myswitcher-udev.rules %{buildroot}%{_sysconfdir}/udev/rules.d/99-myswitcher.rules
install -d -m 755 %{buildroot}%{_datadir}/myswitcher/dictionaries %{buildroot}%{_datadir}/myswitcher/sounds
install -m 644 dictionaries/* %{buildroot}%{_datadir}/myswitcher/dictionaries/
install -m 644 assets/sounds/* %{buildroot}%{_datadir}/myswitcher/sounds/
install -D -m 755 scripts/install-udev-polkit.sh %{buildroot}%{_datadir}/myswitcher/install-udev-polkit.sh
install -D -m 644 systemd/myswitcher-udev.rules %{buildroot}%{_datadir}/myswitcher/myswitcher-udev.rules
install -D -m 644 assets/default-config.toml %{buildroot}%{_datadir}/myswitcher/config.toml

%files
%license LICENSE NOTICE
%doc README.md CHANGELOG.md
%{_bindir}/myswitcherd
%{_bindir}/myswitcher
%{_bindir}/myswitcher-gui
%{_datadir}/applications/myswitcher.desktop
%{_datadir}/icons/hicolor/scalable/apps/myswitcher.svg
%{_datadir}/myswitcher/
%{_userunitdir}/myswitcherd.service
%config(noreplace) %{_sysconfdir}/udev/rules.d/99-myswitcher.rules

%changelog
* Sun Dec 20 2026 StarbenRank <201447777+StarbenRank@users.noreply.github.com> - 0.1.0-1
- Initial RPM release
