; Inno Setup script - run through packaging\build.py, which passes AppVersion and RootDir.

#define AppName "Video Compressor"
#define AppExe "Video Compressor.exe"

[Setup]
AppId={{7E3B5A52-6C1D-4F0E-9A47-2D8C1F6B90A3}
AppName={#AppName}
AppVersion={#AppVersion}
AppVerName={#AppName} {#AppVersion}
AppPublisher=Kanibal02
AppPublisherURL=https://github.com/Kanibal02/video-compressor
AppSupportURL=https://github.com/Kanibal02/video-compressor/issues
DefaultDirName={autopf}\{#AppName}
DisableProgramGroupPage=yes
; Per-user install: no admin prompt, and {autopf} is %LOCALAPPDATA%\Programs
PrivilegesRequired=lowest
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
OutputDir={#RootDir}\dist
OutputBaseFilename=VideoCompressor-Setup-{#AppVersion}
SetupIconFile={#RootDir}\vidcomp\assets\icon.ico
UninstallDisplayIcon={app}\{#AppExe}
UninstallDisplayName={#AppName}
Compression=lzma2/max
SolidCompression=yes
WizardStyle=modern

[Tasks]
Name: "sendto"; Description: "Add to the right-click ""Send to"" menu"
Name: "desktopicon"; Description: "Create a desktop shortcut"; Flags: unchecked

[Files]
Source: "{#RootDir}\dist\{#AppName}\*"; DestDir: "{app}"; Flags: ignoreversion recursesubdirs createallsubdirs

[Icons]
Name: "{autoprograms}\{#AppName}"; Filename: "{app}\{#AppExe}"
Name: "{autodesktop}\{#AppName}"; Filename: "{app}\{#AppExe}"; Tasks: desktopicon
Name: "{usersendto}\{#AppName}"; Filename: "{app}\{#AppExe}"; Tasks: sendto

[Run]
Filename: "{app}\{#AppExe}"; Description: "Launch {#AppName}"; Flags: nowait postinstall skipifsilent
