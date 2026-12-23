#ifndef AppVersion
  #error Supply AppVersion from Cargo.toml
#endif

[Setup]
AppId={{F0751929-750E-4C97-8F69-07AF3F92DE11}
AppName=Hyperfinder
AppVersion={#AppVersion}
AppPublisher=Hyperfinder
AppPublisherURL=https://github.com/hojin7958/HyperSearch
AppUpdatesURL=https://github.com/hojin7958/HyperSearch/releases/latest
VersionInfoVersion={#AppVersion}.0
DefaultDirName={localappdata}\Programs\Hyperfinder
PrivilegesRequired=lowest
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
DisableProgramGroupPage=yes
DisableDirPage=auto
WizardStyle=modern
SetupIconFile=..\assets\quickfind.ico
UninstallDisplayIcon={app}\Hyperfinder.exe
OutputDir={#ReleaseDir}
OutputBaseFilename=Hyperfinder-Setup
Compression=lzma2
SolidCompression=yes
CloseApplications=yes
RestartApplications=no

[Languages]
Name: "korean"; MessagesFile: "compiler:Languages\Korean.isl"
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked

[Files]
Source: "{#ReleaseDir}\Hyperfinder.exe"; DestDir: "{app}"

[Icons]
Name: "{autoprograms}\Hyperfinder"; Filename: "{app}\Hyperfinder.exe"
Name: "{autodesktop}\Hyperfinder"; Filename: "{app}\Hyperfinder.exe"; Tasks: desktopicon

[Run]
; Only updates an older service already registered for this user.
Filename: "{app}\Hyperfinder.exe"; Parameters: "--sync-installed-indexer"; Flags: waituntilterminated runasoriginaluser
Filename: "{app}\Hyperfinder.exe"; Description: "{cm:LaunchProgram,Hyperfinder}"; Flags: nowait postinstall skipifsilent; Check: CanLaunch

[CustomMessages]
korean.Running=기존 Hyperfinder가 실행 중입니다. 트레이 메뉴에서 완전히 종료한 뒤 시작 메뉴에서 새 버전을 실행하세요.
english.Running=Hyperfinder is already running. Exit it from the system tray, then start the new version from the Start menu.

[Code]
function CanLaunch: Boolean;
begin
  Result := not CheckForMutexes('Local\QuickFind.SingleInstance');
end;

procedure CurPageChanged(CurPageID: Integer);
begin
  if (CurPageID = wpFinished) and not CanLaunch then
    WizardForm.FinishedLabel.Caption := CustomMessage('Running');
end;
