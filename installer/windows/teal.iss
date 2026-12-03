#define UninstallKey "Software\Microsoft\Windows\CurrentVersion\Uninstall\{3B68D2DC-69DF-458B-95D9-70C0681F7D89}_is1"
#if BuildArch == "arm64"
  #define SetupArch "arm64"
#else
  #define SetupArch "x64compatible"
#endif

[Setup]
AppId={{3B68D2DC-69DF-458B-95D9-70C0681F7D89}
AppName=Teal
AppVersion={#AppVersion}
DefaultDirName={autopf}\Teal
DisableDirPage=no
AppendDefaultDirName=no
DefaultGroupName=Teal
DisableProgramGroupPage=yes
UninstallFilesDir={app}\teal-uninstall
UninstallDisplayIcon={app}\teal.exe
PrivilegesRequired=lowest
PrivilegesRequiredOverridesAllowed=dialog commandline
ArchitecturesAllowed={#SetupArch}
ArchitecturesInstallIn64BitMode={#SetupArch}
MinVersion=10.0.17763
WizardStyle=modern
Compression=lzma2
SolidCompression=yes
ChangesEnvironment=yes

[Types]
Name: "recommended"; Description: "Recommended installation"
Name: "inbox"; Description: "Use the Windows inbox console host"
Name: "custom"; Description: "Custom installation"; Flags: iscustom

[Components]
Name: "teal"; Description: "Teal terminal"; Types: recommended inbox custom; Flags: fixed
Name: "openconsole"; Description: "OpenConsole and ConPTY (recommended; Kitty images and newer protocols may require this)"; Types: recommended

[Tasks]
Name: "path"; Description: "Add Teal's installation folder to PATH"; Flags: unchecked; Check: CanAddToPath

[Files]
Source: "{#StageDir}\teal.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#StageDir}\teal-conpty\*"; DestDir: "{app}\teal-conpty"; Components: openconsole; Flags: ignoreversion recursesubdirs

[InstallDelete]
Type: files; Name: "{app}\teal-conpty\conpty.dll"; Components: not openconsole
Type: files; Name: "{app}\teal-conpty\OpenConsole.exe"; Components: not openconsole
Type: files; Name: "{app}\teal-conpty\third_party\windows-terminal\LICENSE"; Components: not openconsole
Type: files; Name: "{app}\teal-conpty\third_party\windows-terminal\NOTICE.md"; Components: not openconsole
Type: dirifempty; Name: "{app}\teal-conpty\third_party\windows-terminal"; Components: not openconsole
Type: dirifempty; Name: "{app}\teal-conpty\third_party"; Components: not openconsole
Type: dirifempty; Name: "{app}\teal-conpty"; Components: not openconsole

[Icons]
Name: "{autoprograms}\Teal"; Filename: "{app}\teal.exe"

[Code]
const
  InstallerKey = 'Software\Teal\Installer';

function CanAddToPath: Boolean;
begin
  { Never add a custom, potentially user-writable folder to the machine PATH. }
  Result := not IsAdminInstallMode or
    (CompareText(RemoveBackslashUnlessRoot(WizardDirValue), ExpandConstant('{autopf}\Teal')) = 0);
end;

function EnvironmentKey: String;
begin
  if IsAdminInstallMode then
    Result := 'SYSTEM\CurrentControlSet\Control\Session Manager\Environment'
  else
    Result := 'Environment';
end;

function ReadPath(var Value: String): Boolean;
begin
  Value := '';
  Result := RegQueryStringValue(HKA, EnvironmentKey, 'Path', Value) or
    not RegValueExists(HKA, EnvironmentKey, 'Path');
end;

function SamePath(Left, Right: String): Boolean;
begin
  Left := RemoveBackslashUnlessRoot(RemoveQuotes(Trim(Left)));
  Right := RemoveBackslashUnlessRoot(RemoveQuotes(Trim(Right)));
  Result := CompareText(Left, Right) = 0;
end;

function AddToPath(Directory: String): Boolean;
var
  Value: String;
  Parts: TArrayOfString;
  I: Integer;
begin
  Result := False;
  if (Pos(';', Directory) <> 0) or not ReadPath(Value) then
    Exit;
  Parts := StringSplit(Value, [';'], stAll);
  for I := 0 to GetArrayLength(Parts) - 1 do
    if SamePath(Parts[I], Directory) then
    begin
      Result := True;
      Exit;
    end;
  if Value <> '' then
    Value := Value + ';';
  if not RegWriteStringValue(HKA, InstallerKey, 'PathEntry', Directory) then
    Exit;
  Result := RegWriteExpandStringValue(HKA, EnvironmentKey, 'Path', Value + Directory);
  if not Result then
    RegDeleteValue(HKA, InstallerKey, 'PathEntry');
end;

function RemoveFromPath: Boolean;
var
  Owned, Value: String;
  Parts: TArrayOfString;
  I, Match: Integer;
begin
  Result := False;
  if not RegQueryStringValue(HKA, InstallerKey, 'PathEntry', Owned) then
  begin
    Result := True;
    Exit;
  end;
  if not ReadPath(Value) then
    Exit;
  Parts := StringSplit(Value, [';'], stAll);
  Match := -1;
  for I := 0 to GetArrayLength(Parts) - 1 do
    if Parts[I] = Owned then
      Match := I;
  if Match >= 0 then
  begin
    for I := Match to GetArrayLength(Parts) - 2 do
      Parts[I] := Parts[I + 1];
    SetArrayLength(Parts, GetArrayLength(Parts) - 1);
    if not RegWriteExpandStringValue(HKA, EnvironmentKey, 'Path', StringJoin(';', Parts)) then
      Exit;
  end;
  RegDeleteValue(HKA, InstallerKey, 'PathEntry');
  RegDeleteKeyIfEmpty(HKA, InstallerKey);
  Result := True;
end;

function PrepareToInstall(var NeedsRestart: Boolean): String;
var
  PreviousDir, OtherDir: String;
  OtherScope: Integer;
begin
  Result := '';
  PreviousDir := GetPreviousData('InstallDir', '');
  if (PreviousDir <> '') and not SamePath(PreviousDir, WizardDirValue) then
  begin
    Result := 'Uninstall the existing Teal installation before choosing a different folder.';
    Exit;
  end;
  if IsAdminInstallMode then
    OtherScope := HKCU
  else
    OtherScope := HKLM;
  if RegQueryStringValue(OtherScope, '{#UninstallKey}', 'InstallLocation', OtherDir) and
    SamePath(OtherDir, WizardDirValue) then
    Result := 'This folder already contains Teal installed in the other scope. Choose a different folder.';
end;

procedure RegisterPreviousData(PreviousDataKey: Integer);
begin
  SetPreviousData(PreviousDataKey, 'InstallDir', ExpandConstant('{app}'));
end;

procedure CurStepChanged(CurStep: TSetupStep);
var
  Updated: Boolean;
begin
  if CurStep = ssPostInstall then
  begin
    if WizardIsTaskSelected('path') and CanAddToPath then
      Updated := AddToPath(ExpandConstant('{app}'))
    else
      Updated := RemoveFromPath;
    if not Updated then
      SuppressibleMsgBox('Teal was installed, but Setup could not update PATH.', mbError, MB_OK, IDOK);
  end;
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
begin
  if CurUninstallStep = usUninstall then
    if not RemoveFromPath then
      SuppressibleMsgBox('Setup could not remove the Teal folder from PATH.', mbError, MB_OK, IDOK);
end;
