; Inno Setup script for the Vibe IDE Windows installer.
; Built by packaging/windows/package.sh, which passes:
;   /DAppVersion=0.1.0   the version (from Cargo)
;   /DStageDir=<dir>     a folder holding vibe-gui.exe, vibed.exe,
;                        vibed-linux-x86_64, vibed-linux-aarch64,
;                        README.txt and plugins\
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
; Close a running vibe-gui before replacing it on upgrade (also in a
; silent install: the in-app updater passes /CLOSEAPPLICATIONS too). Setup
; never restarts it through the Restart Manager; the [Run] entry below
; relaunches it after an in-app update instead.
CloseApplications=yes
RestartApplications=no

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked

[Files]
Source: "{#StageDir}\vibe-gui.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#StageDir}\vibed.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#StageDir}\*.dll"; DestDir: "{app}"; Flags: ignoreversion skipifsourcedoesntexist
Source: "{#StageDir}\vibed-linux-x86_64"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#StageDir}\vibed-linux-aarch64"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#StageDir}\README.txt"; DestDir: "{app}"; Flags: ignoreversion isreadme
; First-party plugins (Unity): vibed installs them from here on first start,
; and updates its copy when an upgrade brings a new version.
Source: "{#StageDir}\plugins\*"; DestDir: "{app}\plugins"; Flags: ignoreversion recursesubdirs createallsubdirs

[InstallDelete]
; An upgrade replaces the bundled plugins whole (no files left from the old one).
Type: filesandordirs; Name: "{app}\plugins"

[Icons]
Name: "{userprograms}\Vibe IDE"; Filename: "{app}\vibe-gui.exe"; WorkingDir: "{app}"
Name: "{userdesktop}\Vibe IDE"; Filename: "{app}\vibe-gui.exe"; WorkingDir: "{app}"; Tasks: desktopicon

[Run]
; Interactive installs: the usual "Launch Vibe IDE" checkbox.
Filename: "{app}\vibe-gui.exe"; Description: "{cm:LaunchProgram,Vibe IDE}"; Flags: nowait postinstall skipifsilent
; In-app updates run this installer with
;   /VERYSILENT /SUPPRESSMSGBOXES /CLOSEAPPLICATIONS /NORESTART /RELAUNCH=1
; and quit. A silent install still processes postinstall entries that lack
; skipifsilent (there is no Finished page to untick them), so this one
; starts the new version; skipifnotsilent keeps it out of interactive
; installs, and ShouldRelaunch out of silent installs without /RELAUNCH=1.
Filename: "{app}\vibe-gui.exe"; Description: "{cm:LaunchProgram,Vibe IDE}"; Flags: nowait postinstall skipifnotsilent runasoriginaluser; Check: ShouldRelaunch

[UninstallRun]
; The local daemon keeps vibed.exe open: stop it before its files go.
Filename: "{app}\vibed.exe"; Parameters: "stop"; Flags: runhidden skipifdoesntexist; RunOnceId: "StopVibed"

[Code]
{ An upgrade can't replace a running vibed.exe: stop the local daemon
  first (gracefully; its sessions come back as Exited, as after a
  restart). `vibed stop` succeeds when none is running. }
function PrepareToInstall(var NeedsRestart: Boolean): String;
var
  Vibed: String;
  Code: Integer;
begin
  Result := '';
  Vibed := ExpandConstant('{app}\vibed.exe');
  if FileExists(Vibed) then
    Exec(Vibed, 'stop', '', SW_HIDE, ewWaitUntilTerminated, Code);
end;

{ /RELAUNCH=1 on the command line: start Vibe IDE once a silent install is done. }
function ShouldRelaunch: Boolean;
begin
  Result := ExpandConstant('{param:RELAUNCH|0}') = '1';
end;
