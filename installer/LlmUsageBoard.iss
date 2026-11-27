; Build: dotnet publish ../src/LlmUsageBoard.App -c Release -r win-x64 --self-contained true -o installer/publish
; Compile with Inno Setup 6: ISCC.exe installer/LlmUsageBoard.iss
#define AppName "LLM Usage Board"
#define AppVersion "1.0.0"
#define AppExe "LlmUsageBoard.App.exe"
#ifndef PublishDir
  #define PublishDir SourcePath + "publish"
#endif

[Setup]
AppId={{DC420A26-1D26-4B6F-916B-0383EFD5D953}
AppName={#AppName}
AppVersion={#AppVersion}
AppVerName={#AppName} v{#AppVersion}
AppPublisher=LLM Usage Board
VersionInfoVersion=1.0.0.0
DefaultDirName={localappdata}\Programs\LlmUsageBoard
DefaultGroupName={#AppName}
DisableProgramGroupPage=yes
PrivilegesRequired=lowest
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
MinVersion=10.0.22000
OutputDir=output
OutputBaseFilename=LlmUsageBoard-Setup-1.0.0
Compression=lzma2/ultra64
SolidCompression=yes
WizardStyle=modern
UninstallDisplayIcon={app}\{#AppExe}
CloseApplications=yes
RestartApplications=no
AppMutex=LlmUsageBoard_SingleInstance_Mutex
SetupLogging=yes

[Tasks]
Name: "desktopicon"; Description: "Create a desktop shortcut"; GroupDescription: "Shortcuts:"; Flags: unchecked
Name: "startup"; Description: "Start LLM Usage Board when I sign in"; GroupDescription: "Startup:"; Flags: unchecked

[Files]
Source: "{#PublishDir}\*"; DestDir: "{app}"; Flags: ignoreversion recursesubdirs createallsubdirs

[Icons]
Name: "{autoprograms}\{#AppName}"; Filename: "{app}\{#AppExe}"
Name: "{autodesktop}\{#AppName}"; Filename: "{app}\{#AppExe}"; Tasks: desktopicon
Name: "{userstartup}\{#AppName}"; Filename: "{app}\{#AppExe}"; Parameters: "--tray"; Tasks: startup

[Run]
Filename: "{app}\{#AppExe}"; Description: "Launch {#AppName}"; Flags: nowait postinstall skipifsilent
