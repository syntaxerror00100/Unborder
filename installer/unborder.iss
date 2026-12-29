; Makes the installer, with Inno Setup 6. Build the program first, then run:
;   ISCC.exe installer\unborder.iss
; The result is target\installer\Unborder-setup.exe.

#define Exe "..\target\release\unborder.exe"
#define Version GetStringFileInfo(Exe, "ProductVersion")
; The code also finds its row in the list of tasks by this text.
#define LockScreenText "Let connected devices use the lock screen"

[Setup]
AppId={{8B0D8B7E-5B0B-4C39-9B5C-2F6B3D0B7A41}
AppName=Unborder
AppVersion={#Version}
AppPublisher=syntaxerror00100
AppPublisherURL=https://github.com/syntaxerror00100/Unborder
VersionInfoVersion={#Version}
DefaultDirName={autopf}\Unborder
; No page for the folder: the service for the lock screen runs from it with system rights.
DisableDirPage=yes
DisableProgramGroupPage=yes
DisableReadyPage=yes
; Needed for the firewall rules, and so that only administrators can replace the program.
PrivilegesRequired=admin
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
MinVersion=10.0.17763
WizardStyle=modern
SetupIconFile=..\assets\icon.ico
WizardSmallImageFile=..\assets\icon.png
UninstallDisplayIcon={app}\unborder.exe
UninstallDisplayName=Unborder
OutputDir=..\target\installer
OutputBaseFilename=Unborder-setup
; Running copies are closed below, in every session.
CloseApplications=no

[Messages]
WizardSelectTasks=Install Unborder
SelectTasksDesc=One mouse, one keyboard and one clipboard across all your computers.
SelectTasksLabel2=Unborder starts when you sign in and reconnects your devices by itself. Install it on each computer you want to use together.
FinishedHeadingLabel=Unborder is installed
FinishedLabel=Open Unborder on your other computers too. They find each other by themselves on the same network.

[Tasks]
Name: desktopicon; Description: "Put an icon on the desktop"; Flags: unchecked
Name: administrator; Description: "Let connected devices also control programs that run as administrator"
; Can only be chosen together with the one above.
Name: lockscreen; Description: "{#LockScreenText}"; Flags: unchecked

[Files]
Source: "{#Exe}"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\target\release\unborder-lock.exe"; DestDir: "{app}"; Flags: ignoreversion; Tasks: administrator and lockscreen
Source: "..\LICENSE"; DestDir: "{app}"; DestName: "License.txt"; Flags: ignoreversion
Source: "..\THIRD-PARTY.txt"; DestDir: "{app}"; DestName: "Third-party licenses.txt"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\Unborder"; Filename: "{app}\unborder.exe"
Name: "{autodesktop}\Unborder"; Filename: "{app}\unborder.exe"; Tasks: desktopicon

[Registry]
; Which devices may control programs that run as administrator. Unborder writes this itself.
Root: HKLM; Subkey: "SOFTWARE\Unborder"; Flags: dontcreatekey uninsdeletekey

[Run]
; At home and at work, other devices may connect from anywhere in the network. Elsewhere
; only from the same local network. Unknown devices cannot do anything but ask to pair.
Filename: "{sys}\netsh.exe"; Parameters: "advfirewall firewall add rule name=Unborder dir=in action=allow program=""{app}\unborder.exe"" profile=private,domain"; Flags: runhidden; StatusMsg: "Allowing connections from your other computers..."
Filename: "{sys}\netsh.exe"; Parameters: "advfirewall firewall add rule name=Unborder dir=in action=allow program=""{app}\unborder.exe"" profile=public remoteip=localsubnet"; Flags: runhidden
Filename: "{app}\unborder.exe"; Description: "Open Unborder"; Flags: postinstall nowait skipifsilent runasoriginaluser

[UninstallRun]
Filename: "{sys}\schtasks.exe"; Parameters: "/delete /f /tn Unborder"; Flags: runhidden; RunOnceId: "Task"
Filename: "{sys}\netsh.exe"; Parameters: "advfirewall firewall delete rule name=Unborder"; Flags: runhidden; RunOnceId: "Firewall"

[Code]
const
  WM_CLOSE = $0010;
  LockService = 'UnborderLock';

{ Asks a running copy to quit, which also tells the other devices, and then makes sure. }
procedure StopRunningCopies;
var
  Code: Integer;
  Window: HWND;
begin
  Window := FindWindowByClassName('UnborderMain');
  if Window <> 0 then begin
    PostMessage(Window, WM_CLOSE, 0, 0);
    Sleep(1000);
  end;
  Exec(ExpandConstant('{sys}\taskkill.exe'), '/f /im unborder.exe', '', SW_HIDE, ewWaitUntilTerminated, Code);
end;

{ Runs sc.exe, which looks after services, and says whether that has worked. }
function Sc(Parameters: String): Boolean;
var
  Code: Integer;
begin
  Result := Exec(ExpandConstant('{sys}\sc.exe'), Parameters, '', SW_HIDE, ewWaitUntilTerminated, Code) and (Code = 0);
end;

{ Deletes a program, waiting about ten seconds at most until no process runs from it any more. It
  cannot be deleted before. }
procedure DeleteOnceUnused(FileName: String);
var
  Tries: Integer;
begin
  for Tries := 1 to 100 do begin
    if DeleteFile(FileName) or not FileExists(FileName) then
      Break;
    Sleep(100);
  end;
end;

{ Removes the service for the lock screen and its program, if they are there. }
procedure RemoveLockService;
var
  Code: Integer;
  FileName: String;
begin
  FileName := ExpandConstant('{app}\unborder-lock.exe');
  Sc('stop ' + LockService);
  { sc.exe does not wait until the service and its helper have ended. }
  DeleteOnceUnused(FileName);
  { Before it is ended by force. Windows takes that for an error and would start it again. }
  Sc('delete ' + LockService);
  Exec(ExpandConstant('{sys}\taskkill.exe'), '/f /im unborder-lock.exe', '', SW_HIDE, ewWaitUntilTerminated, Code);
  { What had to be ended by force may need a moment for that. }
  DeleteOnceUnused(FileName);
end;

{ /DIR= can put the program into a folder that every user can change. Then every user could
  replace what runs with system or administrator rights. }
function IsBelowProgramFolder(FileName: String): Boolean;
begin
  Result := Pos(Lowercase(AddBackslash(ExpandConstant('{autopf}'))), Lowercase(ExpandFileName(FileName))) = 1;
end;

{ Whether Unborder starts with administrator rights: if that was chosen, and the folder is safe
  for it. }
function RunsAsAdministrator: Boolean;
begin
  Result := WizardIsTaskSelected('administrator') and IsBelowProgramFolder(ExpandConstant('{app}\unborder.exe'));
end;

{ Says why connected devices get less than was chosen, if the folder is the reason. }
procedure ReportUnsafeFolder;
var
  LockScreen: String;
begin
  LockScreen := '';
  if WizardIsTaskSelected('administrator and lockscreen') then
    LockScreen := ' or use the lock screen';
  SuppressibleMsgBox('Unborder is installed, but connected devices cannot control programs that run as administrator' + LockScreen + '. Other programs could change Unborder in this folder.', mbError, MB_OK, IDOK);
end;

procedure CreateLockService;
var
  FileName: String;
  Tries: Integer;
begin
  FileName := ExpandConstant('{app}\unborder-lock.exe');
  { A service that was deleted before it had ended keeps its name until Windows has noticed that it
    has. This waits about ten seconds at most. }
  for Tries := 1 to 40 do begin
    if not Sc('query ' + LockService) then
      Break;
    Sleep(200);
  end;
  { The path keeps quotes of its own, because of its space. Without them, Windows would try
    C:\Program.exe. }
  if IsBelowProgramFolder(FileName) then
    if Sc('create ' + LockService + ' binPath= "\"' + FileName + '\"" start= auto obj= LocalSystem DisplayName= "Unborder Lock Screen"') then begin
      Sc('description ' + LockService + ' "Lets connected devices use the lock screen of this computer."');
      { After an error, Windows starts it again a minute later, each time. The second line is for
        errors that it reports itself when it ends. Being stopped is none. }
      Sc('failure ' + LockService + ' reset= 0 actions= restart/60000');
      Sc('failureflag ' + LockService + ' 1');
      if Sc('start ' + LockService) then
        Exit;
    end;
  SuppressibleMsgBox('Unborder is installed, but connected devices cannot use the lock screen, because its service could not be set up.', mbError, MB_OK, IDOK);
end;

{ Starts Unborder now, and whenever somebody signs in. The task scheduler can also start it with
  administrator rights without asking every time, which other ways of starting cannot. }
procedure CreateSignInTask;
var
  Service, Task, Action: Variant;
begin
  Service := CreateOleObject('Schedule.Service');
  Service.Connect;
  Task := Service.NewTask(0);
  Task.RegistrationInfo.Description := 'Connects this computer to your other devices when you sign in.';
  Task.Principal.GroupId := 'S-1-5-32-545'; { every user of this computer }
  if RunsAsAdministrator then
    Task.Principal.RunLevel := 1
  else
    Task.Principal.RunLevel := 0;
  Task.Settings.DisallowStartIfOnBatteries := False;
  Task.Settings.StopIfGoingOnBatteries := False;
  Task.Settings.ExecutionTimeLimit := 'PT0S'; { no limit }
  Task.Settings.MultipleInstances := 0; { one for each user }
  Task.Settings.Priority := 4; { normal; the default is below normal }
  Task.Triggers.Create(9); { at sign-in }
  Action := Task.Actions.Create(0);
  Action.Path := ExpandConstant('{app}\unborder.exe');
  Action.Arguments := '--sign-in';
  Task := Service.GetFolder('\').RegisterTaskDefinition('Unborder', Task, 6, Unassigned, Unassigned, 4, Unassigned);
  { Everybody may start it, so that Unborder has the same rights when it is opened again after
    quitting. Only administrators may change it. }
  Task.SetSecurityDescriptor('D:(A;;FA;;;BA)(A;;FA;;;SY)(A;;GRGX;;;BU)', 0);
  Task.Run(Unassigned);
end;

{ The lock screen can only be chosen while administrator rights are. }
procedure TieLockScreen;
var
  Row: Integer;
begin
  Row := 0;
  while WizardForm.TasksList.ItemCaption[Row] <> '{#LockScreenText}' do
    Row := Row + 1;
  if not WizardIsTaskSelected('administrator') then
    WizardForm.TasksList.Checked[Row] := False;
  WizardForm.TasksList.ItemEnabled[Row] := WizardIsTaskSelected('administrator');
end;

procedure TaskClicked(Sender: TObject);
begin
  TieLockScreen;
end;

procedure InitializeWizard;
begin
  WizardForm.TasksList.OnClickCheck := @TaskClicked;
end;

procedure CurPageChanged(CurPageID: Integer);
begin
  if CurPageID = wpSelectTasks then begin
    WizardForm.NextButton.Caption := SetupMessage(msgButtonInstall);
    { For what is chosen already, by an earlier installation for example. }
    TieLockScreen;
  end;
end;

function PrepareToInstall(var NeedsRestart: Boolean): String;
var
  Code: Integer;
begin
  StopRunningCopies;
  { Also if the lock screen stays chosen: the file of a running service cannot be replaced. }
  RemoveLockService;
  { Remove the rules of an earlier version, so that they do not pile up. }
  Exec(ExpandConstant('{sys}\netsh.exe'), 'advfirewall firewall delete rule name=Unborder', '', SW_HIDE, ewWaitUntilTerminated, Code);
  { The task of an earlier version may still have administrator rights in a folder that every user can
    change. A new one without them only comes at the end, and that may never be reached. }
  if not IsBelowProgramFolder(ExpandConstant('{app}\unborder.exe')) then
    Exec(ExpandConstant('{sys}\schtasks.exe'), '/delete /f /tn Unborder', '', SW_HIDE, ewWaitUntilTerminated, Code);
  Result := '';
end;

procedure CurStepChanged(CurStep: TSetupStep);
begin
  if CurStep = ssPostInstall then begin
    { Before Unborder starts, so that the service is there when Unborder looks for it. Both tasks,
      because /TASKS= can choose the lock screen alone. Without administrator rights, the service
      would be of no use. }
    if WizardIsTaskSelected('administrator') and not RunsAsAdministrator then
      ReportUnsafeFolder
    else if WizardIsTaskSelected('administrator and lockscreen') then
      CreateLockService;
    try
      CreateSignInTask;
    except
      SuppressibleMsgBox('Unborder is installed, but it cannot start by itself when you sign in.' + #13#10#13#10 + GetExceptionMessage, mbError, MB_OK, IDOK);
    end;
  end;
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
begin
  if CurUninstallStep = usUninstall then begin
    StopRunningCopies;
    RemoveLockService;
  end;
end;
