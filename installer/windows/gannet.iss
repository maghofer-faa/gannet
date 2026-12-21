; Inno Setup script for gannet's Windows installer.
;
;   iscc /DVersion=0.2.0 /DBinDir=..\..\target\release installer\windows\gannet.iss
;
; Installs the window, the agent and the command line for the current user
; (or for everyone, when run as administrator), with a Start menu entry,
; an optional desktop icon, `gannet` on PATH, and the agent started at
; logon so copies continue after a restart. The window starts the agent
; too when none runs.

#ifndef Version
  #define Version "0.0.0"
#endif
; The version in the file name (the release tag, v included).
#ifndef FileVersion
  #define FileVersion Version
#endif
#ifndef BinDir
  #define BinDir "..\..\target\release"
#endif
#ifndef OutDir
  #define OutDir "..\..\dist"
#endif

[Setup]
AppId={{6C3E7B0A-4F1D-4B8E-9A52-2D7C1E9F0B31}
AppName=gannet
AppVersion={#Version}
AppVerName=gannet {#Version}
AppPublisher=The gannet contributors
AppPublisherURL=https://github.com/maghofer-faa/gannet
AppSupportURL=https://github.com/maghofer-faa/gannet/issues
DefaultDirName={autopf}\gannet
DefaultGroupName=gannet
DisableProgramGroupPage=yes
PrivilegesRequired=lowest
PrivilegesRequiredOverridesAllowed=dialog
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
OutputDir={#OutDir}
OutputBaseFilename=gannet-{#FileVersion}-windows-x86_64-setup
SetupIconFile=..\..\crates\gannet-gui\assets\icon\gannet.ico
UninstallDisplayIcon={app}\gannet-gui.exe
UninstallDisplayName=gannet
ChangesEnvironment=yes
Compression=lzma2/max
SolidCompression=yes
WizardStyle=modern

[Tasks]
Name: "agentlogon"; Description: "Start the gannet agent when I log in (copies continue after a restart)"
Name: "addpath"; Description: "Add the gannet command to PATH"
Name: "desktopicon"; Description: "Create a desktop icon"; Flags: unchecked

[Files]
Source: "{#BinDir}\gannet-gui.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#BinDir}\gannet-agent.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#BinDir}\gannet.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\..\README.md"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\..\LICENSE-MIT"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\..\LICENSE-APACHE"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\gannet"; Filename: "{app}\gannet-gui.exe"
Name: "{autodesktop}\gannet"; Filename: "{app}\gannet-gui.exe"; Tasks: desktopicon

[Registry]
; The agent at logon, for the user who installs: the window starts it
; hidden and exits.
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueType: string; ValueName: "gannet agent"; ValueData: """{app}\gannet-gui.exe"" --start-agent"; Flags: uninsdeletevalue; Tasks: agentlogon

[Run]
Filename: "{app}\gannet-gui.exe"; Parameters: "--start-agent"; Flags: runhidden nowait; Tasks: agentlogon
Filename: "{app}\gannet-gui.exe"; Description: "Open gannet"; Flags: nowait postinstall skipifsilent


[Code]
const
  UserEnv = 'Environment';
  SystemEnv = 'SYSTEM\CurrentControlSet\Control\Session Manager\Environment';

function EnvRoot: Integer;
begin
  if IsAdminInstallMode then Result := HKEY_LOCAL_MACHINE else Result := HKEY_CURRENT_USER;
end;

function EnvKey: String;
begin
  if IsAdminInstallMode then Result := SystemEnv else Result := UserEnv;
end;

function PathHas(Path, Dir: String): Boolean;
begin
  Result := Pos(';' + Uppercase(Dir) + ';', ';' + Uppercase(Path) + ';') > 0;
end;

procedure AddToPath(Dir: String);
var
  Path: String;
begin
  if not RegQueryStringValue(EnvRoot, EnvKey, 'Path', Path) then Path := '';
  if PathHas(Path, Dir) then Exit;
  if (Path <> '') and (Copy(Path, Length(Path), 1) <> ';') then Path := Path + ';';
  RegWriteExpandStringValue(EnvRoot, EnvKey, 'Path', Path + Dir);
end;

procedure RemoveFromPath(Dir: String);
var
  Path: String;
  P: Integer;
begin
  if not RegQueryStringValue(EnvRoot, EnvKey, 'Path', Path) then Exit;
  Path := ';' + Path + ';';
  P := Pos(';' + Uppercase(Dir) + ';', Uppercase(Path));
  if P = 0 then Exit;
  Delete(Path, P, Length(Dir) + 1);
  Path := Copy(Path, 2, Length(Path) - 2);
  RegWriteExpandStringValue(EnvRoot, EnvKey, 'Path', Path);
end;

// Stop the agent installed in {app}, and only that one (other agents, a
// service or test agents elsewhere, keep running). Its copies continue
// when it starts again.
procedure StopInstalledAgent;
var
  Code: Integer;
  Agent: String;
begin
  Agent := ExpandConstant('{app}\gannet-agent.exe');
  if not FileExists(Agent) then Exit;
  Exec(ExpandConstant('{sys}\WindowsPowerShell\v1.0\powershell.exe'),
    '-NoProfile -NonInteractive -Command "Get-Process gannet-agent -ErrorAction SilentlyContinue | ' +
    'Where-Object { $_.Path -eq ''' + Agent + ''' } | Stop-Process -Force"',
    '', SW_HIDE, ewWaitUntilTerminated, Code);
end;

// An update replaces the running agent.
function PrepareToInstall(var NeedsRestart: Boolean): String;
begin
  StopInstalledAgent;
  Result := '';
end;

procedure CurStepChanged(CurStep: TSetupStep);
begin
  if (CurStep = ssPostInstall) and WizardIsTaskSelected('addpath') then
    AddToPath(ExpandConstant('{app}'));
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
begin
  if CurUninstallStep = usUninstall then
    StopInstalledAgent;
  if CurUninstallStep = usPostUninstall then
    RemoveFromPath(ExpandConstant('{app}'));
end;
