# RPM spec for sni-watcher. Built in COPR from a local SRPM produced by
# packaging/build-srpm.sh (source tarball from the git tag + vendored cargo
# deps as Source1 — no rust-*-devel packages needed).
%bcond_without check

Name:           sni-watcher
Version:        0.3.2
Release:        1%{?dist}
Summary:        Standalone StatusNotifierWatcher daemon for a persistent system tray
License:        MIT
URL:            https://github.com/MasonRhodesDev/sni-watcher
Source0:        %{url}/archive/v%{version}/%{name}-%{version}.tar.gz
Source1:        %{name}-%{version}-vendor.tar.xz

BuildRequires:  cargo-rpm-macros >= 24
BuildRequires:  systemd-rpm-macros
%if %{with check}
BuildRequires:  dbus-daemon
%endif
Requires:       systemd
%{?systemd_requires}

%description
A standalone org.kde.StatusNotifierWatcher D-Bus daemon. Hosting the system-tray
registry in a separate, headless process decouples it from the status bar's
lifecycle, so restarting (or freezing) the bar no longer drops tray items.
Applications that register only once stay in the tray across bar restarts; the
bar attaches as a host-only client and re-reads the intact registry.

%prep
# -a1 unpacks the vendor tarball (vendor/ at its root) into the source dir.
%autosetup -p1 -a1
%cargo_prep -v vendor

%build
%cargo_build
%{cargo_license_summary}
%{cargo_license} > LICENSE.dependencies

%install
%cargo_install
install -Dpm0644 dist/sni-watcher.service %{buildroot}%{_userunitdir}/sni-watcher.service
install -Dpm0644 dist/90-sni-watcher.user.preset %{buildroot}%{_userpresetdir}/90-sni-watcher.preset
install -Dpm0644 dist/org.kde.StatusNotifierWatcher.service %{buildroot}%{_datadir}/dbus-1/services/org.kde.StatusNotifierWatcher.service

%if %{with check}
%check
%cargo_test
%endif

%post
%systemd_user_post sni-watcher.service

%preun
%systemd_user_preun sni-watcher.service

%postun
# No restart on upgrade. Chromium/Electron trays treat a failed
# RegisterStatusNotifierItem as fatal for the process lifetime, and a watcher
# restart while the bar runs hands the name through the bar for a moment.
# The running instance keeps working; the new binary takes over at next login
# or via the documented restart recipe in README.md.
%systemd_user_postun sni-watcher.service

%files
%license LICENSE LICENSE.dependencies
%doc README.md
%{_bindir}/sni-watcher
%{_userunitdir}/sni-watcher.service
%{_userpresetdir}/90-sni-watcher.preset
%{_datadir}/dbus-1/services/org.kde.StatusNotifierWatcher.service

%changelog
* Tue Dec 29 2026 Mason Rhodes <mrhodesdev@gmail.com> - 0.3.2-1
- Security update of the D-Bus library (zbus 6.10.0, RUSTSEC-2026-0740).
- No new features and no settings to change. The upgrade does not restart the
  running watcher. The new version takes over at the next login or with the
  restart recipe in README.md.

* Mon Dec 28 2026 Mason Rhodes <mrhodesdev@gmail.com> - 0.3.1-1
- Security update of the D-Bus library (zbus 6.9.0, RUSTSEC-2026-0724).
  Before, another program in the same session could make the watcher stop
  answering until it was restarted, and new tray icons then did not appear.
- Update tokio to 1.54.1, which also closes a security report
  (RUSTSEC-2026-0386).
- No new features and no settings to change. The upgrade does not restart the
  running watcher. The new version takes over at the next login or with the
  restart recipe in README.md.

* Tue Sep 29 2026 Mason Rhodes <mrhodesdev@gmail.com> - 0.3.0-1
- Start before graphical-session-pre.target (WantedBy it, After=dbus.socket
  only). At the previous login the watcher started 27 ms after Slack and in
  the same batch as every XDG autostart app; now it owns the name before any
  of them exist. Upgrading from 0.2.x: run
  `systemctl --user reenable sni-watcher.service` once so the wants link
  moves to the new target.
- Mirror the item registry to $XDG_RUNTIME_DIR/sni-watcher/items on every
  change and restore it at start, keeping items whose bus connection is
  still alive. A crash or restart comes back with the same list.
- Restart=always, RestartSec=0, OOMScoreAdjust=-900.

* Tue Sep 29 2026 Mason Rhodes <mrhodesdev@gmail.com> - 0.2.1-1
- Package upgrades no longer restart the running watcher. The 0.2.0 upgrade
  restarted it while Waybar was running; the name passed through Waybar for a
  moment, Slack's re-registration failed, and Chromium treats that as fatal
  for the process lifetime. The new binary takes over at next login or via
  the restart recipe in the README (stop the bar first).

* Tue Sep 29 2026 Mason Rhodes <mrhodesdev@gmail.com> - 0.2.0-1
- IsStatusNotifierHostRegistered is always true and the watcher no longer
  emits StatusNotifierHostUnregistered on a bar restart. Chromium/Electron
  reads the property once at tray creation and gives up on false; Slack's
  tray init landed inside a 224 ms Waybar restart window at login
  (2026-09-28) and the icon never appeared.
- Order the unit before xdg-desktop-autostart.target so XDG autostart apps
  find the name owned.
- Ship a D-Bus activation file for org.kde.StatusNotifierWatcher
  (SystemdService=sni-watcher.service) for clients that call the name before
  the unit is up.
- Parse "busname/path" registration strings (current Chromium/Electron,
  Slack since 2026-09) as bus name plus object path. 0.1.1 appended
  /StatusNotifierItem to them and Waybar rejected the item.

* Fri Jul 03 2026 Mason Rhodes <mrhodesdev@gmail.com> - 0.1.1-1
- Standardized packaging release: shared CI, arch-repo + COPR pipeline

* Mon Jun 29 2026 Mason Rhodes <mrhodesdev@gmail.com> - 0.1.0-1
- Initial release: standalone StatusNotifierWatcher daemon so the tray registry
  survives Waybar restarts (fixes Slack vanishing after hyprctl reload)
