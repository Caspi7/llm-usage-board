; Inno Setup script for Live LLM Usage Desktop Board
; Synchronized version with Cargo.toml (1.4.4)

#define MyAppName "LLM Usage Board"
#define MyAppVersion "1.4.4"
#define MyAppPublisher "Caspar"
#define MyAppURL "https://github.com/Caspi7/llm-usage-board"
#define MyAppExeName "llm-usage-board.exe"
#define MyAppId "{8D4F6E2A-9B31-4C7A-A123-7E4F5B8C9D01}"

[Setup]
AppId={{#MyAppId}
AppName={#MyAppName}
AppVersion={#MyAppVersion}
AppVerName={#MyAppName} {#MyAppVersion}
AppPublisher={#MyAppPublisher}
AppPublisherURL={#MyAppURL}
AppSupportURL={#MyAppURL}/issues
AppUpdatesURL={#MyAppURL}/releases
DefaultDirName={localappdata}\Programs\{#MyAppName}
DefaultGroupName={#MyAppName}
PrivilegesRequired=lowest
OutputDir=..\target\installer
OutputBaseFilename=LlmUsageBoard_Setup_x64_{#MyAppVersion}
Compression=lzma2/ultra64
SolidCompression=yes
WizardStyle=modern
LicenseFile=..\LICENSE
SetupIconFile=..\assets\LlmUsageBoard.ico
UninstallDisplayIcon={app}\{#MyAppExeName}
CloseApplications=force
CloseApplicationsFilter=*.exe
RestartApplications=no

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked
Name: "startup"; Description: "Start automatically with Windows"; GroupDescription: "Additional options:"; Flags: unchecked

[Files]
Source: "..\target\release\{#MyAppExeName}"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{group}\{#MyAppName}"; Filename: "{app}\{#MyAppExeName}"
Name: "{autodesktop}\{#MyAppName}"; Filename: "{app}\{#MyAppExeName}"; Tasks: desktopicon
Name: "{userstartup}\{#MyAppName}"; Filename: "{app}\{#MyAppExeName}"; Tasks: startup

[Run]
Filename: "{app}\{#MyAppExeName}"; Description: "{cm:LaunchProgram,{#StringChange(MyAppName, '&', '&&')}}"; Flags: nowait postinstall skipifsilent

[Code]
procedure ForceCloseRunningApp;
var
  ResultCode: Integer;
begin
  Exec('taskkill.exe', '/F /IM {#MyAppExeName} /T', '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
  Sleep(300);
end;

function PrepareToInstall(var NeedsRestart: Boolean): String;
begin
  Result := '';
  ForceCloseRunningApp;
end;

function ParseSemVer(const S: String; var Maj, Min, Pat: Integer): Boolean;
var
  Clean, Part: String;
  P1, P2, SuffixPos: Integer;
begin
  Result := False;
  Clean := Trim(S);
  if (Length(Clean) > 0) and ((Clean[1] = 'v') or (Clean[1] = 'V')) then
    Delete(Clean, 1, 1);
  SuffixPos := Pos('+', Clean);
  if SuffixPos > 0 then
    Delete(Clean, SuffixPos, Length(Clean));
  SuffixPos := Pos('-', Clean);
  if SuffixPos > 0 then
    Delete(Clean, SuffixPos, Length(Clean));
  P1 := Pos('.', Clean);
  if P1 = 0 then Exit;
  Part := Copy(Clean, 1, P1 - 1);
  Maj := StrToIntDef(Part, -1);
  Delete(Clean, 1, P1);
  P2 := Pos('.', Clean);
  if P2 = 0 then Exit;
  Part := Copy(Clean, 1, P2 - 1);
  Min := StrToIntDef(Part, -1);
  Delete(Clean, 1, P2);
  Pat := StrToIntDef(Clean, -1);
  Result := (Maj >= 0) and (Min >= 0) and (Pat >= 0);
end;

function CompareSemVer(const A, B: String): Integer;
var
  AMaj, AMin, APat, BMaj, BMin, BPat: Integer;
begin
  Result := 0;
  if (not ParseSemVer(A, AMaj, AMin, APat)) or (not ParseSemVer(B, BMaj, BMin, BPat)) then
    Exit;
  if AMaj <> BMaj then begin
    if AMaj > BMaj then Result := 1 else Result := -1;
    Exit;
  end;
  if AMin <> BMin then begin
    if AMin > BMin then Result := 1 else Result := -1;
    Exit;
  end;
  if APat <> BPat then begin
    if APat > BPat then Result := 1 else Result := -1;
    Exit;
  end;
end;

function ExtractJsonTagName(const Body: String): String;
var
  KeyPos, ColonPos, Q1, Q2: Integer;
  Sub: String;
begin
  Result := '';
  KeyPos := Pos('"tag_name"', Body);
  if KeyPos = 0 then Exit;
  Sub := Copy(Body, KeyPos + 10, 128);
  ColonPos := Pos(':', Sub);
  if ColonPos = 0 then Exit;
  Sub := Copy(Sub, ColonPos + 1, Length(Sub));
  Q1 := Pos('"', Sub);
  if Q1 = 0 then Exit;
  Sub := Copy(Sub, Q1 + 1, Length(Sub));
  Q2 := Pos('"', Sub);
  if Q2 = 0 then Exit;
  Result := Copy(Sub, 1, Q2 - 1);
end;

function FetchLatestGitHubTag(): String;
var
  Http: Variant;
  RespText: String;
begin
  Result := '';
  try
    Http := CreateOleObject('WinHttp.WinHttpRequest.5.1');
    Http.SetTimeouts(2500, 2500, 2500, 2500);
    Http.Open('GET', 'https://api.github.com/repos/Caspi7/llm-usage-board/releases/latest', False);
    Http.SetRequestHeader('User-Agent', 'LLM-Usage-Board-Installer/{#MyAppVersion}');
    Http.SetRequestHeader('Accept', 'application/vnd.github+json');
    Http.Send();
    if Http.Status = 200 then begin
      RespText := String(Http.ResponseText);
      Result := ExtractJsonTagName(RespText);
    end;
  except
    Result := '';
  end;
end;

function IsUpdateMode(): Boolean;
var
  I: Integer;
begin
  Result := True;
  for I := 1 to ParamCount() do
    if CompareText(ParamStr(I), '/UPDATE') = 0 then
      Exit;
  Result := False;
end;

function InitializeSetup(): Boolean;
var
  InstalledVer, LatestTag, NewestLocalVer: String;
  ErrorCode: Integer;
  UninstallKey: String;
begin
  Result := True;
  ForceCloseRunningApp;
  if WizardSilent() or IsUpdateMode() then
    Exit;

  { 1. Check currently installed version }
  NewestLocalVer := '{#MyAppVersion}';
  UninstallKey := 'Software\Microsoft\Windows\CurrentVersion\Uninstall\{#MyAppId}_is1';
  if RegQueryStringValue(HKCU, UninstallKey, 'DisplayVersion', InstalledVer) then begin
    if CompareSemVer(InstalledVer, '{#MyAppVersion}') > 0 then begin
      if MsgBox('A newer version (' + InstalledVer + ') of {#MyAppName} is already installed. Do you want to continue installing {#MyAppVersion}?', mbConfirmation, MB_YESNO) = IDNO then begin
        Result := False;
        Exit;
      end;
      NewestLocalVer := InstalledVer;
    end;
  end;

  { 2. Live check against GitHub Releases }
  LatestTag := FetchLatestGitHubTag();
  if CompareSemVer(LatestTag, NewestLocalVer) > 0 then begin
    if MsgBox('A newer release (' + LatestTag + ') of {#MyAppName} is available on GitHub (this installer is v{#MyAppVersion}).' + #13#10 + #13#10 + 'Open the GitHub Releases page to download the latest installer?', mbConfirmation, MB_YESNO) = IDYES then begin
      if ShellExec('open', '{#MyAppURL}/releases/latest', '', '', SW_SHOWNORMAL, ewNoWait, ErrorCode) then
        Result := False
      else
        MsgBox('Could not open GitHub Releases. Setup will continue with the bundled version.', mbInformation, MB_OK);
    end;
  end;
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
var
  DataDir: String;
begin
  if (CurUninstallStep <> usPostUninstall) or UninstallSilent() then
    Exit;

  DataDir := ExpandConstant('{localappdata}\LlmUsageBoard');
  if not DirExists(DataDir) then
    Exit;

  if MsgBox('Delete your LLM Usage Board history, settings, and saved API keys?' + #13#10 + DataDir,
      mbConfirmation, MB_YESNO or MB_DEFBUTTON2) = IDYES then begin
    if not DelTree(DataDir, True, True, True) then
      MsgBox('Some user data could not be removed from:' + #13#10 + DataDir, mbInformation, MB_OK);
  end;
end;
