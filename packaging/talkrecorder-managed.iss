#ifndef CommonInstaller
  #error CommonInstaller is required
#endif

#include CommonInstaller

[Setup]
VersionInfoVersion={#ProductVersion}
VersionInfoTextVersion={#ProductVersion}
VersionInfoProductTextVersion={#ProductVersion}
SignTool=developer
SignedUninstaller=yes
SignedUninstallerDir={#SignedOutput}
