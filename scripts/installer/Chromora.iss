#ifndef StagePath
  #error "StagePath points to the verified Windows payload."
#endif
#ifndef VersionName
  #error "VersionName is required."
#endif
#ifndef NumericVersion
  #error "NumericVersion is required."
#endif
#ifndef InstallerOutput
  #error "InstallerOutput is required."
#endif

[Setup]
AppId={{DB07078D-A35B-4D71-8E4A-03614498302E}
AppName=FrameDye
AppVersion={#VersionName}
AppPublisher=FrameDye
AppPublisherURL=https://github.com/Winsiby/Chromora-Rust
VersionInfoVersion={#NumericVersion}.0
DefaultDirName={userpf}\FrameDye
DefaultGroupName=FrameDye
DisableProgramGroupPage=yes
PrivilegesRequired=lowest
ArchitecturesAllowed=x64os
ArchitecturesInstallIn64BitMode=x64os
UninstallDisplayIcon={app}\chromora.exe
SetupIconFile=..\..\assets\branding\chromora-app-icon.ico
OutputDir={#InstallerOutput}
OutputBaseFilename=FrameDye-{#VersionName}-Windows-x64-Setup
Compression=lzma2
SolidCompression=yes
WizardStyle=modern
CloseApplications=yes
RestartApplications=no
MinVersion=10.0

[Files]
Source: "{#StagePath}\*"; DestDir: "{app}"; Flags: ignoreversion recursesubdirs createallsubdirs

[Icons]
Name: "{group}\FrameDye"; Filename: "{app}\chromora.exe"; WorkingDir: "{app}"
Name: "{autodesktop}\FrameDye"; Filename: "{app}\chromora.exe"; WorkingDir: "{app}"; Tasks: desktopicon

[Tasks]
Name: desktopicon; Description: "{cm:CreateDesktopIcon}"; Flags: unchecked

[Run]
Filename: "{app}\chromora.exe"; WorkingDir: "{app}"; Description: "{cm:LaunchProgram,FrameDye}"; Flags: nowait postinstall skipifsilent
