# For COPR: turn on "Enable internet access during builds" (cargo downloads crates).
Name:           whyslow
Version:        0.2.0
Release:        1%{?dist}
Summary:        Explains in plain words why your Linux machine is slow
License:        MIT
URL:            https://github.com/hmodymac8-droid/whyslow
Source0:        %{url}/archive/v%{version}/%{name}-%{version}.tar.gz

BuildRequires:  cargo >= 1.88
BuildRequires:  rust >= 1.88
BuildRequires:  gcc
BuildRequires:  systemd-rpm-macros
Recommends:     libnotify

# The release profile already strips the binary.
%global debug_package %{nil}

%description
whyslow reads the kernel's pressure-stall counters to find out what programs
are waiting for, names the cause in plain words and suggests a fix. It has a
live dashboard, a background recorder and a mode for watching one game.

%prep
%autosetup

%build
cargo build --release --locked

%check
cargo test --release --locked

%install
install -Dpm0755 target/release/whyslow %{buildroot}%{_bindir}/whyslow
install -Dpm0644 contrib/whyslow.service %{buildroot}%{_userunitdir}/whyslow.service

%post
%systemd_user_post whyslow.service

%preun
%systemd_user_preun whyslow.service

%files
%license LICENSE
%doc README.md
%{_bindir}/whyslow
%{_userunitdir}/whyslow.service

%changelog
* Tue Dec 22 2026 Ahmed Hussain <250235878+hmodymac8-droid@users.noreply.github.com> - 0.2.0-1
- First package
