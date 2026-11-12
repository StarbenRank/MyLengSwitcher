Name:           myswitcher
Version:        0.1.0
Release:        1%{?dist}
Summary:        Offline keyboard layout auto-switcher for Linux

License:        MIT
URL:            https://github.com/myswitcher/myswitcher
Source0:        %{name}-%{version}.tar.gz

BuildRequires:  cargo, rustc, gtk3-devel, libappindicator-gtk3-devel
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
install -D -m 644 assets/default-config.toml %{buildroot}%{_sysconfdir}/myswitcher/config.toml
install -D -m 644 systemd/myswitcherd.service %{buildroot}%{_userunitdir}/myswitcherd.service
install -D -m 644 systemd/myswitcher-udev.rules %{buildroot}%{_sysconfdir}/udev/rules.d/99-myswitcher.rules

%files
%{_bindir}/myswitcherd
%{_bindir}/myswitcher
%{_bindir}/myswitcher-gui
%{_datadir}/applications/myswitcher.desktop
%{_datadir}/icons/hicolor/scalable/apps/myswitcher.svg
%config(noreplace) %{_sysconfdir}/myswitcher/config.toml
%{_userunitdir}/myswitcherd.service
%config(noreplace) %{_sysconfdir}/udev/rules.d/99-myswitcher.rules

%changelog
* Fri May 01 2026 MySwitcher Team <team@myswitcher.dev> - 0.1.0-1
- Initial RPM release
