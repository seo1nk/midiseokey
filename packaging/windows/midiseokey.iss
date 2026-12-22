; Installer for Windows, made with Inno Setup 6 by `cargo xtask dist`.
; Recordings and settings stay after an uninstall.

[Setup]
; Never change this. An update finds the installed app by it.
AppId={{CCF3A2E4-8E4C-49BB-91D0-09F455D1BD5C}
AppName=midiseokey
AppVersion={#Version}
AppVerName=midiseokey {#Version}
AppPublisher=seo1nk
AppPublisherURL=https://github.com/seo1nk/midiseokey
VersionInfoVersion={#Version}
DefaultDirName={autopf}\midiseokey
DisableProgramGroupPage=yes
; Installs for one user without asking for an administrator.
PrivilegesRequired=lowest
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
MinVersion=10.0
OutputDir={#OutputDir}
OutputBaseFilename=midiseokey-{#Version}-windows-x64-setup
Compression=lzma2
SolidCompression=yes
WizardStyle=modern
SetupIconFile=..\icon\midiseokey.ico
CloseApplications=yes
RestartApplications=no
UninstallDisplayIcon={app}\midiseokey.exe

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"
Name: "japanese"; MessagesFile: "compiler:Languages\Japanese.isl"

[Files]
Source: "{#SourceDir}\*"; DestDir: "{app}"; Flags: ignoreversion recursesubdirs

[Icons]
Name: "{autoprograms}\midiseokey"; Filename: "{app}\midiseokey.exe"

[Run]
Filename: "{app}\midiseokey.exe"; Description: "{cm:LaunchProgram,midiseokey}"; Flags: nowait postinstall skipifsilent
