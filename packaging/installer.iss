; Inno Setup 6 script for Video Compressor 2.x (the Rust app).
;
; Build it with packaging\build.ps1, which stages the files and passes:
;   AppVersion         the workspace version from Cargo.toml, e.g. 2.0.0 (also in the file name)
;   AppVersionNumeric  the same without a pre-release suffix, e.g. 2.0.0 (Windows version info)
;   RootDir            the repository root
;   StageDir           the staged app folder (default: <RootDir>\target\package\Video Compressor)
;
; Upgrades: the AppId is the one 1.0.0 used, so this installs over 1.x in place (same folder,
; same uninstall entry). The app's update checker downloads VideoCompressor-Setup-<version>.exe
; from the GitHub release and starts it with
;   /SILENT /SUPPRESSMSGBOXES /NOCANCEL /NORESTART /CLOSEAPPLICATIONS /LOG=<download folder>\setup.log
; (crates\update\src\install.rs) after the app has started to quit; the [Run] section below
; restarts the app after such a silent update. If setup fails, nothing restarts the app; the
; app notices at its next start that it is still the old version (crates\gui\src\updates.rs)
; and points at that log.

#ifndef AppVersion
  #error AppVersion is not defined - build with packaging\build.ps1
#endif
#ifndef RootDir
  #error RootDir is not defined - build with packaging\build.ps1
#endif
#ifndef AppVersionNumeric
  #define AppVersionNumeric AppVersion
#endif
#ifndef StageDir
  #define StageDir RootDir + "\target\package\Video Compressor"
#endif

#define AppName "Video Compressor"
; Must stay "Video Compressor.exe": the Start menu, desktop and Send to shortcuts of 1.x
; installs, the app's own Send to toggle and the updater all point at this name.
#define AppExe "Video Compressor.exe"
; vidcomp_shell::APP_USER_MODEL_ID - the app sets the same id on its window at start-up, so a
; pinned shortcut and the running window share one taskbar button.
#define AppUserModelID "kanibals.videocompressor"
; vidcomp_shell::SHORTCUT_DESCRIPTION
#define ShortcutComment "Compress videos to a target size"
; vidcomp_core::RUNNING_MUTEX_NAME - held by the app and by vidcomp.exe while they run. Only the
; uninstaller looks at it ([Code] InitializeUninstall). It is deliberately not [Setup] AppMutex:
; setup closes the app through Restart Manager instead, which a silent update depends on.
#define RunningMutex "VideoCompressorRunning"

[Setup]
; Same AppId as 1.0.0 - never change it, or 2.x installs side by side instead of upgrading.
AppId={{7E3B5A52-6C1D-4F0E-9A47-2D8C1F6B90A3}
AppName={#AppName}
AppVersion={#AppVersion}
AppVerName={#AppName} {#AppVersion}
AppPublisher=Kanibal02
AppPublisherURL=https://github.com/Kanibal02/video-compressor
AppSupportURL=https://github.com/Kanibal02/video-compressor/issues
AppUpdatesURL=https://github.com/Kanibal02/video-compressor/releases
DefaultDirName={autopf}\{#AppName}
DisableProgramGroupPage=yes
; Per-user install: no admin prompt, and {autopf} is %LOCALAPPDATA%\Programs. The updater
; starts setup without elevation, so this must stay "lowest".
PrivilegesRequired=lowest
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
; Rust's x86_64-pc-windows-msvc target needs Windows 10 or newer.
MinVersion=10.0
OutputDir={#RootDir}\dist
; The update checker only recognises assets named VideoCompressor-Setup-<version>.exe
; (crates\update\src\release.rs, SETUP_PREFIX).
OutputBaseFilename=VideoCompressor-Setup-{#AppVersion}
SetupIconFile={#RootDir}\crates\gui\assets\icon.ico
UninstallDisplayIcon={app}\{#AppExe}
UninstallDisplayName={#AppName}
VersionInfoVersion={#AppVersionNumeric}
VersionInfoProductName={#AppName}
VersionInfoProductTextVersion={#AppVersion}
VersionInfoDescription={#AppName} Setup
Compression=lzma2/max
SolidCompression=yes
WizardStyle=modern
; The app cannot be detected with AppMutex: its single-instance mutex is
; Local\kanibals.videocompressor-<user SID> (crates\shell\src\instance\pipe.rs), a name setup
; cannot know. Restart Manager finds it through the files instead. "force": during a silent
; update the app is already on its way out, and an exe that is still running when setup gets
; there must not make the update fail; an interactive install asks first, as usual.
CloseApplications=force
; Relaunching is done by the [Run] section (the app does not register with Restart Manager);
; letting Restart Manager restart it as well could start it twice.
RestartApplications=no
; Two setups at once (a double-click while an update runs) would fight over the files.
SetupMutex=VideoCompressorSetupMutex

[Tasks]
Name: "sendto"; Description: "Add to the right-click ""Send to"" menu"
Name: "desktopicon"; Description: "Create a desktop shortcut"; Flags: unchecked

[InstallDelete]
; Left behind by the 1.x build (Python + PyInstaller): its runtime folder. Everything else 1.x
; installed ("Video Compressor.exe", LICENSE.txt, ffmpeg\*) is replaced by 2.x files of the
; same name. Settings, learned calibration and the log live in %APPDATA%\Video Compressor (or
; in settings.json / video-compressor.log next to the exe for portable use) and are not touched.
Type: filesandordirs; Name: "{app}\_internal"

[Files]
Source: "{#StageDir}\*"; DestDir: "{app}"; Flags: ignoreversion recursesubdirs createallsubdirs

[Icons]
Name: "{autoprograms}\{#AppName}"; Filename: "{app}\{#AppExe}"; WorkingDir: "{app}"; Comment: "{#ShortcutComment}"; AppUserModelID: "{#AppUserModelID}"
Name: "{autodesktop}\{#AppName}"; Filename: "{app}\{#AppExe}"; WorkingDir: "{app}"; Comment: "{#ShortcutComment}"; AppUserModelID: "{#AppUserModelID}"; Tasks: desktopicon
; Same file the app's own Output > Explorer toggle manages ("Video Compressor.lnk" in the Send to
; folder, vidcomp_shell::SHORTCUT_NAME), so the two never create a second entry. SendToWanted
; keeps a silent update from re-adding an entry the user removed in the app.
Name: "{usersendto}\{#AppName}"; Filename: "{app}\{#AppExe}"; WorkingDir: "{app}"; Comment: "{#ShortcutComment}"; Tasks: sendto; Check: SendToWanted

[UninstallDelete]
; The Send to entry may have been created by the app's own toggle rather than by setup, in
; which case the uninstall log does not know it; remove it either way so no dead entry stays.
Type: files; Name: "{usersendto}\{#AppName}.lnk"
; What the in-app updater left in the temp folder (crates\update\src\lib.rs,
; default_download_dir): a downloaded installer (about 90 MB), a partial download, setup's log.
Type: filesandordirs; Name: "{%TEMP|{localappdata}\Temp}\VideoCompressor-update"

[Run]
; Interactive install: the usual "Launch" checkbox on the last page.
Filename: "{app}\{#AppExe}"; Description: "Launch {#AppName}"; WorkingDir: "{app}"; Flags: nowait postinstall skipifsilent
; Silent update (what the in-app updater runs): the app closed itself for the update and told
; the user it would restart, so start it again. A silent first install does not start it.
Filename: "{app}\{#AppExe}"; WorkingDir: "{app}"; Flags: nowait; Check: IsSilentUpdate

[Code]
var
  WasInstalled: Boolean;
  SendToExisted: Boolean;
  DesktopTaskWasSelected: Boolean;

// Decided before anything is installed: afterwards the files and the uninstall entry exist
// either way. The key name is the AppId above plus "_is1" (Inno Setup's convention).
function InitializeSetup(): Boolean;
var
  Key: String;
  Tasks: String;
begin
  Key := 'Software\Microsoft\Windows\CurrentVersion\Uninstall\{7E3B5A52-6C1D-4F0E-9A47-2D8C1F6B90A3}_is1';
  WasInstalled := RegKeyExists(HKCU, Key) or RegKeyExists(HKLM, Key);
  SendToExisted := FileExists(ExpandConstant('{usersendto}\{#AppName}.lnk'));
  // The tasks ticked in the previous install (Inno Setup keeps them in the uninstall key,
  // comma-separated): only a desktop shortcut that setup made may be removed by setup.
  if not RegQueryStringValue(HKCU, Key, 'Inno Setup: Selected Tasks', Tasks) then
    if not RegQueryStringValue(HKLM, Key, 'Inno Setup: Selected Tasks', Tasks) then
      Tasks := '';
  DesktopTaskWasSelected := Pos(',desktopicon,', ',' + Lowercase(Tasks) + ',') > 0;
  Result := True;
end;

function IsSilentUpdate(): Boolean;
begin
  Result := WizardSilent and WasInstalled;
end;

// The app's Output tab can add or remove the Send to entry after an install, so setup's
// remembered task selection may be out of date. A silent update keeps whatever the user has
// now; an interactive reinstall shows the current state in the checkbox and then does what
// the checkbox says (see CurPageChanged / CurStepChanged).
function SendToWanted(): Boolean;
begin
  if WizardSilent and WasInstalled then
    Result := SendToExisted
  else
    Result := True;
end;

var
  TasksPageShown: Boolean;

procedure CurPageChanged(CurPageID: Integer);
begin
  // Only the first time the page appears, so Back / Next keeps the user's own choice.
  if (CurPageID = wpSelectTasks) and WasInstalled and not TasksPageShown then
  begin
    TasksPageShown := True;
    if SendToExisted then
      WizardSelectTasks('sendto')
    else
      WizardSelectTasks('!sendto');
  end;
end;

procedure CurStepChanged(CurStep: TSetupStep);
begin
  // Unticking "Send to" in the wizard removes an existing entry (whoever created it).
  if (CurStep = ssPostInstall) and not WizardSilent and not WizardIsTaskSelected('sendto') then
    DeleteFile(ExpandConstant('{usersendto}\{#AppName}.lnk'));
  // The same for the desktop shortcut, which setup itself never removes when its task was
  // ticked in an earlier install and is unticked now. Only then: a shortcut of the same
  // name that the user made (say, dragged from the Start menu) is left alone.
  if (CurStep = ssPostInstall) and not WizardSilent and DesktopTaskWasSelected
    and not WizardIsTaskSelected('desktopicon') then
    DeleteFile(ExpandConstant('{autodesktop}\{#AppName}.lnk'));
end;

// Files of a running program cannot be deleted: uninstalling with the app open (or while
// vidcomp.exe encodes) would leave the exe and the folder behind with no uninstall entry
// left to remove them. Ask to close it first. A silent uninstall cannot ask and goes on.
function InitializeUninstall(): Boolean;
begin
  Result := True;
  if UninstallSilent then
    Exit;
  while CheckForMutexes('{#RunningMutex}') do
  begin
    if MsgBox('{#AppName} is still running.' + #13#10 + #13#10 +
      'Close it (and let any running vidcomp command finish), then click OK to go on.',
      mbError, MB_OKCANCEL) <> IDOK then
    begin
      Result := False;
      Exit;
    end;
  end;
end;
