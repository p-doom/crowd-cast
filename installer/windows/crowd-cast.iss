; Inno Setup script for the crowd-cast Windows agent.
;
; Per-user install (no admin / UAC): the agent stores its config under %APPDATA%
; and autostarts via the HKCU Run key, so nothing needs machine-wide privileges.
;
; Build with scripts/build-windows-installer.ps1, which compiles the release
; binary, stages it with WinSparkle.dll and the OBS runtime in one folder, and
; passes the version + that folder in via /D defines:
;   ISCC /DAppVersion=1.0.3 /DAppVersionInfo=1.0.3.0 /DSourceDir=<payload> crowd-cast.iss
; With -Sign it also passes /DSIGN and the crowdcastsign sign tool (/S), so ISCC
; signs the uninstaller (also Setup's temporary self-copy) and the setup. Smart
; App Control blocks those unless they are signed too (PDOOM-1913).

#ifndef AppVersion
#define AppVersion "0.0.0-dev"
#endif
#ifndef AppVersionInfo
#define AppVersionInfo "0.0.0.0"
#endif
#ifndef SourceDir
#define SourceDir "..\..\dist\payload"
#endif

#define AppName "crowd-cast"
#define AppExe "crowd-cast-agent.exe"
#define AppPublisher "p-doom"
#define AppUrl "https://github.com/p-doom/crowd-cast"
; Must match APP_AUMID in src/ui/aumid_windows.rs so toast notifications are
; branded by this shortcut.
#define AppUserModelId "dev.crowd-cast.agent"

[Setup]
; Stable across versions — do not change (identifies the app for upgrades/uninstall).
AppId={{30A7FFF9-6F71-4B85-B83D-97C8C31D5E33}
AppName={#AppName}
AppVersion={#AppVersion}
VersionInfoVersion={#AppVersionInfo}
AppPublisher={#AppPublisher}
AppPublisherURL={#AppUrl}
AppSupportURL={#AppUrl}
DefaultDirName={localappdata}\Programs\{#AppName}
DefaultGroupName={#AppName}
DisableProgramGroupPage=yes
DisableDirPage=auto
PrivilegesRequired=lowest
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
; Close a running agent (Restart Manager) before replacing its files. The agent shuts
; down on Restart Manager's request (PDOOM-1929); "force" ends it if it doesn't, which
; agents before that fix never do. Without it the install aborts (exit code 5) and an
; auto-update fails (PDOOM-1973).
CloseApplications=force
RestartApplications=no
; Always write a Setup log; DeinitializeSetup below copies it to the agent's log folder,
; which the agent uploads, so a failed update can be diagnosed (PDOOM-1973).
SetupLogging=yes
OutputDir=..\..\dist
OutputBaseFilename=crowd-cast-setup
SetupIconFile=..\..\resources\windows\crowd-cast.ico
UninstallDisplayIcon={app}\{#AppExe}
UninstallDisplayName={#AppName}
WizardStyle=modern
Compression=lzma2
SolidCompression=yes
#ifdef SIGN
SignTool=crowdcastsign
#endif

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Files]
; Everything in the staged payload: the agent, WinSparkle.dll (auto-updater) and
; the OBS runtime (obs.dll, codec DLLs, data\, obs-plugins\). The runtime used to
; be downloaded on first launch; shipping it lets every binary carry our signature,
; which Smart App Control requires (PDOOM-1913). ignoreversion so an update also
; replaces a runtime an older version downloaded.
Source: "{#SourceDir}\*"; DestDir: "{app}"; Flags: ignoreversion recursesubdirs createallsubdirs
; Licenses: OBS is GPL, so its license and a notice saying where its source is
; (attached to every Windows release by the release workflow) ship with it.
Source: "licenses\*"; DestDir: "{app}\licenses"; Flags: ignoreversion
Source: "..\..\LICENSE.md"; DestDir: "{app}\licenses"; DestName: "crowd-cast-LICENSE.txt"; Flags: ignoreversion

[Icons]
; Start Menu shortcut placed directly under Programs at the SAME path the agent
; uses for its runtime fallback (src/ui/aumid_windows.rs), so the running app
; finds it and does not create a duplicate. The AppUserModelID makes toast
; notifications resolve to this shortcut (name + icon = crowd-cast).
Name: "{userprograms}\{#AppName}"; Filename: "{app}\{#AppExe}"; \
    IconFilename: "{app}\{#AppExe}"; AppUserModelID: "{#AppUserModelId}"

[Registry]
; The autostart Run value is created by the app (wizard "start at login"); make
; sure uninstall removes it. dontcreatekey + ValueType none = no-op on install.
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; \
    ValueType: none; ValueName: "{#AppName}"; Flags: dontcreatekey uninsdeletevalue

[Run]
; Interactive install: offer a "Launch crowd-cast" checkbox on the Finish page.
Filename: "{app}\{#AppExe}"; Description: "Launch {#AppName}"; \
    Flags: nowait postinstall skipifsilent
; Silent auto-update: WinSparkle runs this installer with /VERYSILENT, so the
; checkbox above is skipped. Relaunch the agent automatically (only when silent)
; so it keeps running across updates, mirroring macOS Sparkle's relaunch.
Filename: "{app}\{#AppExe}"; Flags: nowait runhidden; Check: WizardSilent

[UninstallRun]
; Stop a running agent so its files can be removed.
Filename: "{sys}\taskkill.exe"; Parameters: "/F /IM {#AppExe}"; \
    Flags: runhidden; RunOnceId: "StopAgent"

[UninstallDelete]
; OBS writes config and caches into {app} at runtime, and installs from before the
; runtime was bundled downloaded it there, so remove the whole install directory.
Type: filesandordirs; Name: "{app}"

[Code]
const
  // How long a silent install waits for an exiting agent (see PrepareToInstall).
  AgentExitWaitMs = 30000;

// True while a running agent holds the installed exe: an exe that is running can't be
// opened for writing.
function AgentExeInUse(): Boolean;
var
  Exe: String;
  Stream: TFileStream;
begin
  Result := False;
  Exe := ExpandConstant('{app}\{#AppExe}');
  if not FileExists(Exe) then
    Exit;
  try
    Stream := TFileStream.Create(Exe, fmOpenReadWrite or fmShareDenyNone);
    Stream.Free;
  except
    Result := True;
  end;
end;

// Present while this Setup runs. The agent quits on Restart Manager's close request
// only while it exists, so a close request from another installer (a GPU driver
// replacing a DLL that OBS has loaded) doesn't stop the recording (crash_win.rs).
function InstallerMarker(): String;
begin
  Result := ExpandConstant('{localappdata}\crowd-cast\agent\data\installer-running');
end;

// Runs before Setup asks Restart Manager to close apps that hold our files. A silent
// install is an auto-update: the agent started this installer and is quitting, which
// takes up to about 15 s (it stops the recording first). Restart Manager gave up on
// an agent that was still exiting, and the update aborted (PDOOM-1973), so let the
// agent finish exiting first. Restart Manager closes whatever is still running after
// the wait.
function PrepareToInstall(var NeedsRestart: Boolean): String;
var
  Waited: Integer;
begin
  Result := '';
  if DirExists(ExtractFileDir(InstallerMarker())) then
    SaveStringToFile(InstallerMarker(), GetDateTimeString('yyyy-mm-dd hh:nn:ss', '-', ':'), False);
  if not WizardSilent then
    Exit;
  Waited := 0;
  while AgentExeInUse() and (Waited < AgentExitWaitMs) do
  begin
    Sleep(500);
    Waited := Waited + 500;
  end;
  if Waited > 0 then
  begin
    if AgentExeInUse() then
      Log(Format('Agent still running after %d ms; Restart Manager will close it', [Waited]))
    else
      Log(Format('Agent exited after %d ms', [Waited]));
  end;
end;

// Copy this run's Setup log into the agent's log folder (%LOCALAPPDATA%\crowd-cast\
// agent\data\Logs), which the agent uploads as install-<time>.log. Without it, failed
// updates left no trace in the fleet logs (PDOOM-1973). Best-effort: Setup still has
// the log open, so read it with full sharing.
procedure DeinitializeSetup();
var
  LogDir: String;
  Src, Dst: TFileStream;
begin
  DeleteFile(InstallerMarker());
  LogDir := ExpandConstant('{localappdata}\crowd-cast\agent\data\Logs');
  if (ExpandConstant('{log}') = '') or not DirExists(LogDir) then
    Exit;
  try
    Src := TFileStream.Create(ExpandConstant('{log}'), fmOpenRead or fmShareDenyNone);
    try
      Dst := TFileStream.Create(LogDir + '\install-' +
        GetDateTimeString('yyyy-mm-dd-hhnnss', #0, #0) + '.log', fmCreate);
      try
        Dst.CopyFrom(Src, 0, 65536);
      finally
        Dst.Free;
      end;
    finally
      Src.Free;
    end;
  except
  end;
end;
