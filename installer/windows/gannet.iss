; Inno Setup script for gannet's Windows installer.
;
;   iscc /DVersion=0.2.0 /DBinDir=..\..\target\release installer\windows\gannet.iss
;
; Installs the window, the agent and the command line for the current user
; (or for everyone, when run as administrator), with a Start menu entry,
; an optional desktop icon, `gannet` on PATH, and the agent started at
; logon so copies continue after a restart. The window starts the agent
; too when none runs.
;
; An update or an uninstall stops the agent. While that would interrupt a
; copy (or something else, see `gannet agent-busy`), an update offers to wait
; and an uninstall asks first. A silent one changes nothing and ends with an
; exit code other than 0 (an update: 7), unless it is given /STOPCOPIES.
;
; gannet's window updates itself with a silent run of the new Setup and
; /OPENWINDOW: Setup closes the window, and opens it again at the end.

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

; "Copy with gannet..." in Explorer's context menu, for files and folders
; alike. A click hands everything selected to the object MenuClass in one
; call, and Windows starts gannet's window for it unless one is open
; (crates/gannet-gui/src/explorer_menu.rs).
#define MenuClass "{{C1385FDB-20E1-4067-9828-22633533C4EA}"
#define MenuKey "Software\Classes\AllFilesystemObjects\shell\gannet"

; "Paste with gannet" in the menu of a folder, a drive, and the empty space in
; one (the desktop too). It copies what is on the clipboard there without
; opening a window (crates/gannet-gui/src/paste.rs).
#define PasteFolder "Software\Classes\Directory\shell\gannet.paste"
#define PasteInside "Software\Classes\Directory\Background\shell\gannet.paste"
#define PasteDrive "Software\Classes\Drive\shell\gannet.paste"

; Ctrl+Shift+V is turned on in gannet's settings, not here: the window then
; adds this value to what Windows starts at logon (LOGON_NAME in paste.rs).
; It is started again after an update, and goes with an uninstall.
#define RunKey "Software\Microsoft\Windows\CurrentVersion\Run"
#define PasteKeyName "gannet paste key"

; The agent at logon: a tick in Setup, and a switch in gannet's settings
; (LOGON_NAME in crates/gannet-gui/src/autostart.rs). In an update, the tick is
; as the switch was left.
#define AgentName "gannet agent"

; What `gannet agent-busy` ends with when the agent should not be stopped.
#define BusyCode 3

[Setup]
AppId={{6C3E7B0A-4F1D-4B8E-9A52-2D7C1E9F0B31}
AppName=gannet
AppVersion={#Version}
AppVerName=gannet {#Version}
AppPublisher=The gannet contributors
AppPublisherURL=https://github.com/maghofer/gannet
AppSupportURL=https://github.com/maghofer/gannet/issues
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
ChangesAssociations=yes
Compression=lzma2/max
SolidCompression=yes
WizardStyle=modern

[Tasks]
Name: "agentlogon"; Description: "Start the gannet agent when I log in (copies continue after a restart)"
Name: "addpath"; Description: "Add the gannet command to PATH"
Name: "contextmenu"; Description: "Add ""Copy with gannet"" and ""Paste with gannet"" to the context menu of files and folders"
Name: "desktopicon"; Description: "Create a desktop icon"; Flags: unchecked

[Files]
; First, as an update unpacks it early to ask whether the agent is busy, and
; to stop it.
Source: "{#BinDir}\gannet.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#BinDir}\gannet-gui.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#BinDir}\gannet-agent.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\..\README.md"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\..\LICENSE-MIT"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\..\LICENSE-APACHE"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\gannet"; Filename: "{app}\gannet-gui.exe"
Name: "{autodesktop}\gannet"; Filename: "{app}\gannet-gui.exe"; Tasks: desktopicon

[Registry]
; The agent at logon, for the user who installs: the window starts it
; hidden and exits.
Root: HKCU; Subkey: "{#RunKey}"; ValueType: string; ValueName: "{#AgentName}"; ValueData: """{app}\gannet-gui.exe"" --start-agent"; Flags: uninsdeletevalue; Tasks: agentlogon
Root: HKCU; Subkey: "{#RunKey}"; ValueType: none; ValueName: "{#AgentName}"; Flags: deletevalue uninsdeletevalue dontcreatekey; Tasks: not agentlogon
; The context menu, for this user or for everyone. Unticked in a later Setup,
; it goes away, unless gannet's settings turned it on. What they turned off
; stays hidden: a value in the user's key does that (LegacyDisable), and
; nothing here removes it (crates/gannet-sys/src/menu_entry.rs).
Root: HKA; Subkey: "{#MenuKey}"; ValueType: string; ValueName: "MUIVerb"; ValueData: "Copy with gannet…"; Flags: uninsdeletekey; Tasks: contextmenu
Root: HKA; Subkey: "{#MenuKey}"; ValueType: string; ValueName: "Icon"; ValueData: """{app}\gannet-gui.exe"""; Tasks: contextmenu
Root: HKA; Subkey: "{#MenuKey}"; ValueType: string; ValueName: "MultiSelectModel"; ValueData: "Player"; Tasks: contextmenu
Root: HKA; Subkey: "{#MenuKey}\command"; ValueType: string; ValueName: "DelegateExecute"; ValueData: "{#MenuClass}"; Tasks: contextmenu
Root: HKA; Subkey: "Software\Classes\CLSID\{#MenuClass}"; ValueType: string; ValueData: "Copy with gannet"; Flags: uninsdeletekey; Tasks: contextmenu
Root: HKA; Subkey: "Software\Classes\CLSID\{#MenuClass}\LocalServer32"; ValueType: string; ValueData: """{app}\gannet-gui.exe"""; Tasks: contextmenu
Root: HKA; Subkey: "{#MenuKey}"; ValueType: none; Flags: deletekey dontcreatekey; Tasks: not contextmenu; Check: not FromSettings('{#MenuKey}')
Root: HKA; Subkey: "Software\Classes\CLSID\{#MenuClass}"; ValueType: none; Flags: deletekey dontcreatekey; Tasks: not contextmenu; Check: not FromSettings('{#MenuKey}')
Root: HKA; Subkey: "{#PasteFolder}"; ValueType: string; ValueName: "MUIVerb"; ValueData: "Paste with gannet"; Flags: uninsdeletekey; Tasks: contextmenu
Root: HKA; Subkey: "{#PasteFolder}"; ValueType: string; ValueName: "Icon"; ValueData: """{app}\gannet-gui.exe"""; Tasks: contextmenu
Root: HKA; Subkey: "{#PasteFolder}\command"; ValueType: string; ValueData: """{app}\gannet-gui.exe"" --paste ""%V"""; Tasks: contextmenu
Root: HKA; Subkey: "{#PasteFolder}"; ValueType: none; Flags: deletekey dontcreatekey; Tasks: not contextmenu; Check: not FromSettings('{#PasteFolder}')
Root: HKA; Subkey: "{#PasteInside}"; ValueType: string; ValueName: "MUIVerb"; ValueData: "Paste with gannet"; Flags: uninsdeletekey; Tasks: contextmenu
Root: HKA; Subkey: "{#PasteInside}"; ValueType: string; ValueName: "Icon"; ValueData: """{app}\gannet-gui.exe"""; Tasks: contextmenu
Root: HKA; Subkey: "{#PasteInside}\command"; ValueType: string; ValueData: """{app}\gannet-gui.exe"" --paste ""%V"""; Tasks: contextmenu
Root: HKA; Subkey: "{#PasteInside}"; ValueType: none; Flags: deletekey dontcreatekey; Tasks: not contextmenu; Check: not FromSettings('{#PasteInside}')
Root: HKA; Subkey: "{#PasteDrive}"; ValueType: string; ValueName: "MUIVerb"; ValueData: "Paste with gannet"; Flags: uninsdeletekey; Tasks: contextmenu
Root: HKA; Subkey: "{#PasteDrive}"; ValueType: string; ValueName: "Icon"; ValueData: """{app}\gannet-gui.exe"""; Tasks: contextmenu
Root: HKA; Subkey: "{#PasteDrive}\command"; ValueType: string; ValueData: """{app}\gannet-gui.exe"" --paste ""%V"""; Tasks: contextmenu
Root: HKA; Subkey: "{#PasteDrive}"; ValueType: none; Flags: deletekey dontcreatekey; Tasks: not contextmenu; Check: not FromSettings('{#PasteDrive}')
; What Settings turned on or off goes with an uninstall too.
Root: HKCU; Subkey: "{#MenuKey}"; ValueType: none; Flags: uninsdeletekey dontcreatekey
Root: HKCU; Subkey: "Software\Classes\CLSID\{#MenuClass}"; ValueType: none; Flags: uninsdeletekey dontcreatekey
Root: HKCU; Subkey: "{#PasteFolder}"; ValueType: none; Flags: uninsdeletekey dontcreatekey
Root: HKCU; Subkey: "{#PasteInside}"; ValueType: none; Flags: uninsdeletekey dontcreatekey
Root: HKCU; Subkey: "{#PasteDrive}"; ValueType: none; Flags: uninsdeletekey dontcreatekey
Root: HKCU; Subkey: "{#RunKey}"; ValueType: none; ValueName: "{#PasteKeyName}"; Flags: uninsdeletevalue dontcreatekey

[Run]
Filename: "{app}\gannet-gui.exe"; Parameters: "--paste-key"; Flags: nowait runasoriginaluser; Check: PasteKeyOn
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
// when it starts again. Gannet is the gannet.exe to do it with, which gives
// up after a while. No Windows script does this: on some PCs, the program
// that runs those hangs when it starts, and Setup would hang with it.
procedure StopInstalledAgent(Gannet: String);
var
  Code: Integer;
  Agent: String;
begin
  Agent := ExpandConstant('{app}\gannet-agent.exe');
  if not FileExists(Agent) then Exit;
  if not Exec(Gannet, 'stop-agent "' + Agent + '"', '', SW_HIDE, ewWaitUntilTerminated, Code) then
    Log('Cannot run gannet stop-agent: ' + SysErrorMessage(Code))
  else
    Log(Format('gannet stop-agent ended with exit code %d', [Code]));
end;

// Whether gannet's settings put the entry in Key into the context menu.
function FromSettings(Key: String): Boolean;
begin
  Result := RegValueExists(HKEY_CURRENT_USER, Key, 'FromSettings');
end;

var
  LogonTickSet: Boolean;

// In an update, whether the agent starts at logon is ticked as it is now, and
// not as it was in the last Setup: gannet's settings may have changed it since.
// Tasks given on the command line win.
procedure CurPageChanged(CurPageID: Integer);
begin
  if (CurPageID <> wpSelectTasks) or LogonTickSet then Exit;
  LogonTickSet := True;
  if not FileExists(ExpandConstant('{app}\gannet-agent.exe')) then Exit;
  if (ExpandConstant('{param:tasks|-}') <> '-') or (ExpandConstant('{param:mergetasks|-}') <> '-') then Exit;
  if RegValueExists(HKEY_CURRENT_USER, '{#RunKey}', '{#AgentName}') then
    WizardSelectTasks('agentlogon')
  else
    WizardSelectTasks('!agentlogon');
end;

// Whether Ctrl+Shift+V is on in gannet's settings.
function PasteKeyOn: Boolean;
begin
  Result := RegValueExists(HKEY_CURRENT_USER, '{#RunKey}', '{#PasteKeyName}');
end;

// End what runs of gannet-gui.exe without a window that shows: what waits for
// Ctrl+Shift+V, and the icons of pasted copies (the agent makes those, and
// goes on with them later). The classes are CLASS in
// crates/gannet-sys/src/paste_key.rs and tray.rs.
procedure StopPasting;
var
  I: Integer;
  Window: HWND;
  Name: String;
begin
  for I := 1 to 50 do
  begin
    Name := 'gannet.paste-key';
    Window := FindWindowByClassName(Name);
    if Window = 0 then
    begin
      Name := 'gannet.paste';
      Window := FindWindowByClassName(Name);
    end;
    if Window = 0 then Exit;
    PostMessage(Window, 16 { WM_CLOSE }, 0, 0);
    Sleep(100);
  end;
  Log('Still there: ' + Name);
end;

function Given(Param: String): Boolean;
var
  I: Integer;
begin
  Result := False;
  for I := 1 to ParamCount do
    if CompareText(ParamStr(I), Param) = 0 then Result := True;
end;

function StopCopiesGiven: Boolean;
begin
  Result := Given('/STOPCOPIES');
end;

// What stopping the agent installed in {app} would interrupt now, as a
// sentence; empty when nothing. Gannet is the gannet.exe to ask with.
function BusyWith(Gannet: String): String;
var
  Code: Integer;
  Agent: String;
  Output: TExecOutput;
begin
  Result := '';
  Agent := ExpandConstant('{app}\gannet-agent.exe');
  if not FileExists(Agent) then Exit;
  Result := 'Setup can''t tell whether gannet is copying.';
  try
    if not ExecAndCaptureOutput(Gannet, 'agent-busy "' + Agent + '"', '', SW_HIDE,
      ewWaitUntilTerminated, Code, Output) then
      Log('Cannot run gannet agent-busy: ' + SysErrorMessage(Code))
    else if Code = 0 then
      Result := ''
    else if (Code = {#BusyCode}) and (GetArrayLength(Output.StdOut) > 0) then
      Result := Output.StdOut[0]
    else
      Log(Format('gannet agent-busy ended with exit code %d', [Code]));
  except
    Log('Cannot run gannet agent-busy: ' + GetExceptionMessage);
  end;
end;

var
  Waiting, StopWaiting: Boolean;
  // Setup went ahead: from here on, the window gets closed.
  GoesAhead: Boolean;

// While Setup waits, Cancel ends the waiting and not Setup.
procedure CancelButtonClick(CurPageID: Integer; var Cancel, Confirm: Boolean);
begin
  if Waiting then
  begin
    StopWaiting := True;
    Cancel := False;
    Confirm := False;
  end;
end;

// Wait until the agent can be stopped, or until Cancel. Returns what it is
// still busy with.
function WaitForAgent(Gannet, Why: String): String;
var
  Page: TOutputMarqueeProgressWizardPage;
  I: Integer;
begin
  Result := Why;
  Page := CreateOutputMarqueeProgressPage('Waiting for gannet',
    'The update goes on by itself as soon as nothing would be interrupted.');
  StopWaiting := False;
  Waiting := True;
  Page.Show;
  try
    WizardForm.CancelButton.Visible := True;
    WizardForm.CancelButton.Enabled := True;
    while (Result <> '') and not StopWaiting do
    begin
      Page.SetText(Result, 'Cancel stops waiting; you can then still choose what to do.');
      for I := 1 to 40 do
        if not StopWaiting then
        begin
          Page.Animate;
          Sleep(50);
        end;
      if not StopWaiting then Result := BusyWith(Gannet);
    end;
  finally
    Waiting := False;
    Page.Hide;
  end;
end;

// An update replaces the running agent, but interrupts a copy only when
// told to. A text returned here is shown, and Setup changes nothing.
function PrepareToInstall(var NeedsRestart: Boolean): String;
var
  Gannet, Why: String;
begin
  Result := '';
  Gannet := ExpandConstant('{tmp}\gannet.exe');
  // The new one, as the installed one may not know how to stop the agent.
  if FileExists(ExpandConstant('{app}\gannet-agent.exe')) then
    ExtractTemporaryFile('gannet.exe');
  if not StopCopiesGiven and FileExists(ExpandConstant('{app}\gannet-agent.exe')) then
  begin
    Why := BusyWith(Gannet);
    while Why <> '' do
    begin
      Log('Not stopping the agent: ' + Why);
      if WizardSilent then
      begin
        Result := Why + ' Nothing was changed. Run Setup again later, or with /STOPCOPIES to update anyway.';
        Exit;
      end;
      case SuppressibleTaskDialogMsgBox('Update gannet now?',
        Why + #13#10#13#10 +
        'Updating now interrupts this. Copies to this PC go on when gannet runs again. ' +
        'Another PC that copies from this one may have to start its copy again, and ' +
        'an offer or a request to pair that waits for an answer is lost.',
        mbConfirmation, MB_YESNOCANCEL, ['Wait'#13#10'Update as soon as nothing would be interrupted',
        'Update now'#13#10'Interrupt what gannet is doing'], 0, IDCANCEL) of
        IDYES: Why := WaitForAgent(Gannet, Why);
        IDNO: Why := '';
      else
        begin
          Result := Why + ' Nothing was changed. Go back to try again, or run Setup again later.';
          Exit;
        end;
      end;
    end;
  end;
  StopInstalledAgent(Gannet);
  StopPasting;
  GoesAhead := True;
end;

// The window that started this update is gone, so it comes back however the
// update went; it also starts the agent. When Setup refused, it is still
// there.
procedure DeinitializeSetup;
var
  Code: Integer;
begin
  if GoesAhead and Given('/OPENWINDOW') then
    ExecAsOriginalUser(ExpandConstant('{app}\gannet-gui.exe'), '', '', SW_SHOWNORMAL, ewNoWait, Code);
end;

// Without the agent, nothing continues the copies: ask first.
function InitializeUninstall: Boolean;
var
  Why: String;
begin
  Result := True;
  if StopCopiesGiven then Exit;
  Why := BusyWith(ExpandConstant('{app}\gannet.exe'));
  if Why = '' then Exit;
  Log('Not stopping the agent: ' + Why);
  Result := not UninstallSilent;
  if Result then
    Result := SuppressibleTaskDialogMsgBox('Uninstall gannet now?',
      Why + #13#10#13#10 +
      'Uninstalling now interrupts this, and what is not copied yet stays uncopied.',
      mbConfirmation, MB_OKCANCEL, ['Uninstall now'#13#10'Interrupt what gannet is doing'], 0, IDCANCEL) = IDOK;
end;

procedure CurStepChanged(CurStep: TSetupStep);
begin
  if (CurStep = ssPostInstall) and WizardIsTaskSelected('addpath') then
    AddToPath(ExpandConstant('{app}'));
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
begin
  if CurUninstallStep = usUninstall then
  begin
    StopInstalledAgent(ExpandConstant('{app}\gannet.exe'));
    StopPasting;
  end;
  if CurUninstallStep = usPostUninstall then
    RemoveFromPath(ExpandConstant('{app}'));
end;
