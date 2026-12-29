#ifdef Preview
#define Product "xivReplay Beta"
#define Package PreviewPackage
#else
#define Product "xivReplay"
#define Package "xivReplay"
#endif
#define Payload "..\dist\" + Package
#define Version GetStringFileInfo(Payload + "\xivReplay.exe", "FileVersion")

[Setup]
AppId={#Product}
AppName={#Product}
AppVersion={#Version}
AppVerName={#Product} {#Version}
#ifdef Preview
VersionInfoVersion={#NumericVersion}
#else
VersionInfoVersion={#Version}
#endif
VersionInfoProductName={#Product}
VersionInfoDescription={#Product} Setup
AppPublisher={#Product}
OutputDir=..\dist
OutputBaseFilename={#Package}-Setup
SetupIconFile=assets\xivReplay.ico
UninstallDisplayIcon={app}\xivReplay.exe
UninstallDisplayName={#Product}
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
MinVersion=10.0
PrivilegesRequired=lowest
Uninstallable=not IsPortableUpdate
CreateUninstallRegKey=not IsPortableUpdate
DefaultDirName={localappdata}\Programs\{#Product}
DisableDirPage=auto
DisableProgramGroupPage=yes
DisableWelcomePage=yes
DisableReadyPage=yes
WizardStyle=modern dark
WizardSmallImageFile=assets\xivReplay.png
Compression=lzma2/max
SolidCompression=yes
SetupMutex=Local\xivReplay.Setup
AppMutex=Local\ReplayLite.Instance.3
CloseApplications=no
RestartApplications=no

[Languages]
Name: "ru"; MessagesFile: "compiler:Languages\Russian.isl"

[Messages]
SetupAppRunningError=Закройте xivReplay или Replay Lite через «Выход» в трее. Затем нажмите «ОК», чтобы продолжить установку.
UninstallAppRunningError=Закройте xivReplay или Replay Lite через «Выход» в трее. Затем нажмите «ОК», чтобы продолжить удаление.

[Tasks]
Name: "desktopicon"; Description: "Создать ярлык на рабочем столе"

[Files]
Source: "{#Payload}\xivReplay.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#Payload}\tools\ffmpeg.exe"; DestDir: "{app}\tools"; Flags: ignoreversion
Source: "{#Payload}\tools\ffprobe.exe"; DestDir: "{app}\tools"; Flags: ignoreversion
Source: "{#Payload}\tools\FFMPEG-LICENSE.txt"; DestDir: "{app}\tools"; Flags: ignoreversion
Source: "{#Payload}\tools\FFMPEG-README.txt"; DestDir: "{app}\tools"; Flags: ignoreversion
#ifdef GpuWorker
Source: "{#Payload}\tools\Test-NVENC.cmd"; DestDir: "{app}\tools"; Flags: ignoreversion
Source: "{#Payload}\tools\xiv-gpu-v2.exe"; DestDir: "{app}\tools"; Flags: ignoreversion
Source: "{#Payload}\tools\xiv-gpu-v2-notice.txt"; DestDir: "{app}\tools"; Flags: ignoreversion
Source: "{#Payload}\tools\xiv-gpu-v2-source.tar.xz"; DestDir: "{app}\tools"; Flags: ignoreversion
#endif
Source: "{#Payload}\README.md"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#Payload}\LICENSE"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#Payload}\THIRD-PARTY-LICENSES.txt"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#Payload}\RUNTIME-PATCH.txt"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#Payload}\VALIDATION.md"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#Payload}\SHA256SUMS.txt"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{userprograms}\{#Product}"; Filename: "{app}\xivReplay.exe"; WorkingDir: "{app}"; Check: not IsPortableUpdate
Name: "{userdesktop}\{#Product}"; Filename: "{app}\xivReplay.exe"; WorkingDir: "{app}"; Tasks: desktopicon; Check: not IsPortableUpdate

[Run]
Filename: "{app}\xivReplay.exe"; WorkingDir: "{app}"; Description: "Запустить xivReplay"; Flags: nowait postinstall skipifsilent

Filename: "{app}\xivReplay.exe"; WorkingDir: "{app}"; Flags: nowait; Check: RestartAfterUpdate

[Code]
var
  ReplacingVersion: Boolean;

procedure CurStepChanged(Step: TSetupStep);
var
  Previous, DataDir: String;
begin
  if Step = ssInstall then
    ReplacingVersion := GetVersionNumbersString(ExpandConstant('{app}\xivReplay.exe'), Previous)
      and (Previous <> '{#Version}.0');
  if (Step = ssPostInstall) and ReplacingVersion then
  begin
    DataDir := ExpandConstant('{localappdata}\xivReplay');
    if ForceDirectories(DataDir) then
      SaveStringToFile(DataDir + '\update-pending.txt', '{#Version}', False);
  end;
end;

procedure CurUninstallStepChanged(Step: TUninstallStep);
var
  Value, Key: String;
begin
  if Step = usUninstall then
  begin
    Key := 'Software\Microsoft\Windows\CurrentVersion\Run';
    if RegQueryStringValue(HKCU, Key, 'xivReplay', Value) and
       (CompareText(Value, '"' + ExpandConstant('{app}\xivReplay.exe') + '" --startup') = 0) then
      RegDeleteValue(HKCU, Key, 'xivReplay');
  end;
end;

function ManagedUpdate: Boolean;
begin
  Result := WizardSilent and (ExpandConstant('{param:XIVUPDATE|0}') = '2');
end;

function IsPortableUpdate: Boolean;
begin
  Result := ManagedUpdate and (ExpandConstant('{param:XIVPORTABLE|0}') = '1');
end;

function RestartAfterUpdate: Boolean;
begin
  // Builds 0.9.0 and 0.9.1 already pass XIVUPDATE=1.
  Result := ManagedUpdate or (WizardSilent and (ExpandConstant('{param:XIVUPDATE|0}') = '1'));
end;

// Allow an in-place update, but keep portable copies and unrelated files safe.
function CheckDestination: String;
var
  Folder, Previous: String;
  Entry: TFindRec;
begin
  Result := '';
  Folder := AddBackslash(ExpandConstant('{app}'));
  if ManagedUpdate then
  begin
    if (CompareText(AddBackslash(ExpandConstant('{param:DIR|}')), Folder) <> 0) or
        not FileExists(Folder + 'xivReplay.exe') then
    begin
      Result := 'Не найдена исходная папка xivReplay.';
      Exit;
    end;
    if IsPortableUpdate then
    begin
      if FileExists(Folder + 'unins000.dat') or FileExists(Folder + 'unins000.exe') or
          not FileExists(Folder + 'tools\ffmpeg.exe') or not FileExists(Folder + 'tools\ffprobe.exe') then
        Result := 'Эта папка не содержит переносимую сборку xivReplay.';
      Exit;
    end;
  end;
  if RegQueryStringValue(HKCU, 'Software\Microsoft\Windows\CurrentVersion\Uninstall\{#Product}_is1',
      'InstallLocation', Previous) and (Previous <> '') then
  begin
    if CompareText(AddBackslash(Previous), Folder) <> 0 then
      Result := 'Для переноса xivReplay сначала удалите установленную версию через параметры Windows.';
    Exit;
  end;
  if FindFirst(Folder + '*', Entry) then
  try
    repeat
      if (Entry.Name <> '.') and (Entry.Name <> '..') then
      begin
        Result := 'В этой папке уже есть файлы. Выберите пустую папку или создайте новую для xivReplay.';
        Break;
      end;
    until not FindNext(Entry);
  finally
    FindClose(Entry);
  end;
end;

function NextButtonClick(CurPageID: Integer): Boolean;
var
  Problem: String;
begin
  Result := True;
  if (CurPageID = wpSelectDir) and not WizardSilent then
  begin
    Problem := CheckDestination;
    Result := Problem = '';
    if not Result then MsgBox(Problem, mbError, MB_OK);
  end;
end;

function PrepareToInstall(var NeedsRestart: Boolean): String;
begin
  Result := CheckDestination;
end;
