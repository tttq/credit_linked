Name:           ai-free-router
Version:        @VERSION@
Release:        1%{?dist}
Summary:        Multi-platform AI credit manager and OpenAI-compatible account router

License:        MIT
URL:            https://github.com/
Source0:        credit-ui
Source1:        ai-free-router.desktop
Source2:        ai-free-router.png

Requires:       libxkbcommon
Requires:       wayland
Requires:       fontconfig
Requires:       freetype
Requires:       mesa-libGL
Requires:       libX11
Requires:       libxcb
Requires:       vulkan-loader

%description
AI Free Router is a desktop application that manages accounts, daily
check-ins and quotas for multiple AI coding tools (Trae / WorkBuddy /
MiniMax / Qoder / ZCode / CodeArts), and exposes an OpenAI-compatible
gateway for local clients.

%install
install -d %{buildroot}%{_bindir}
install -d %{buildroot}%{_datadir}/applications
install -d %{buildroot}%{_datadir}/icons/hicolor/256x256/apps

install -m 0755 %{_sourcedir}/credit-ui %{buildroot}%{_bindir}/credit-ui
install -m 0644 %{_sourcedir}/ai-free-router.desktop %{buildroot}%{_datadir}/applications/ai-free-router.desktop
install -m 0644 %{_sourcedir}/ai-free-router.png %{buildroot}%{_datadir}/icons/hicolor/256x256/apps/ai-free-router.png

%files
%{_bindir}/credit-ui
%{_datadir}/applications/ai-free-router.desktop
%{_datadir}/icons/hicolor/256x256/apps/ai-free-router.png

%changelog
* Fri Dec 18 2026 AI Free Router <noreply@localhost> - @VERSION@-1
- Release @VERSION@