; Inno Setup script for the Vibe IDE Windows installer.
; Built by packaging/windows/package.sh, which passes:
;   /DAppVersion=0.1.0   the version (from Cargo)
;   /DStageDir=<dir>     a folder holding vibe-gui.exe, vibed-linux-x86_64,
;                        vibed-linux-aarch64 and README.txt
;   /DOutDir=<dir>       where VibeIDE-Setup-<version>-x86_64.exe goes
;
; Per-user install (no admin) into %LOCALAPPDATA%\Programs\Vibe IDE.
; Running a newer installer upgrades in place: the AppId below must never
; change.

#ifndef AppVersion
  #error AppVersion is required (/DAppVersion=x.y.z)
#endif
#ifndef StageDir
  #error StageDir is required (/DStageDir=...)
#endif
#ifndef OutDir
  #define OutDir "."
#endif

[Setup]
AppId={{7F04E2C4-82FC-4DD4-82B0-CD0E1F039C05}
AppName=Vibe IDE
AppVersion={#AppVersion}
AppVerName=Vibe IDE {#AppVersion}
AppPublisher=John-Willikers
AppPublisherURL=https://github.com/John-Willikers/vibe-ide
AppSupportURL=https://github.com/John-Willikers/vibe-ide/issues
AppUpdatesURL=https://github.com/John-Willikers/vibe-ide/releases
VersionInfoVersion={#AppVersion}.0
VersionInfoProductName=Vibe IDE
VersionInfoCompany=John-Willikers
VersionInfoDescription=Vibe IDE installer
PrivilegesRequired=lowest
DefaultDirName={localappdata}\Programs\Vibe IDE
DisableProgramGroupPage=yes
DisableDirPage=auto
UsePreviousAppDir=yes
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
OutputDir={#OutDir}
OutputBaseFilename=VibeIDE-Setup-{#AppVersion}-x86_64
SetupIconFile=..\..\assets\icon\vibe-ide.ico
UninstallDisplayIcon={app}\vibe-gui.exe
UninstallDisplayName=Vibe IDE
WizardStyle=modern
Compression=lzma2/max
SolidCompression=yes
; Close a running vibe-gui before replacing it on upgrade.
CloseApplications=yes
RestartApplications=no

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked

[Files]
Source: "{#StageDir}\vibe-gui.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#StageDir}\*.dll"; DestDir: "{app}"; Flags: ignoreversion skipifsourcedoesntexist
Source: "{#StageDir}\vibed-linux-x86_64"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#StageDir}\vibed-linux-aarch64"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#StageDir}\README.txt"; DestDir: "{app}"; Flags: ignoreversion isreadme

[Icons]
Name: "{userprograms}\Vibe IDE"; Filename: "{app}\vibe-gui.exe"; WorkingDir: "{app}"
Name: "{userdesktop}\Vibe IDE"; Filename: "{app}\vibe-gui.exe"; WorkingDir: "{app}"; Tasks: desktopicon

[Run]
Filename: "{app}\vibe-gui.exe"; Description: "{cm:LaunchProgram,Vibe IDE}"; Flags: nowait postinstall skipifsilent
