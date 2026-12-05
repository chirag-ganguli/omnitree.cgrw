; OmniTree Windows installer (Inno Setup 6)
;
; Build (from the repository root, after `cargo build --release --target x86_64-pc-windows-msvc`):
;   ISCC.exe /DAppVersion=0.1.0 installer\windows\omnitree.iss
;
; Output: dist\OmniTree-windows-x64-setup.exe
;
; Silent upgrade used by the in-app updater:
;   OmniTree-windows-x64-setup.exe /SILENT /SUPPRESSMSGBOXES /NORESTART /CLOSEAPPLICATIONS /RELAUNCH

#ifndef AppVersion
  #define AppVersion "0.0.0"
#endif
#ifndef SourceExe
  #define SourceExe "..\..\target\x86_64-pc-windows-msvc\release\omnitree.exe"
#endif

[Setup]
; Never change AppId: Windows uses it to recognise upgrades of the same app.
AppId={{E79169D6-8791-486A-B302-7B64D86A675F}
AppName=OmniTree
AppVersion={#AppVersion}
AppVerName=OmniTree {#AppVersion}
AppPublisher=Chirag Ganguli
AppPublisherURL=https://chiragganguli.com
AppCopyright=Copyright (C) 2026 Chirag Ganguli. Licensed under GPL-3.0-only.
DefaultDirName={autopf}\OmniTree
DefaultGroupName=OmniTree
DisableProgramGroupPage=yes
; OmniTree reads the raw NTFS $MFT and therefore runs elevated; install machine-wide.
PrivilegesRequired=admin
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
MinVersion=10.0
OutputDir=..\..\dist
OutputBaseFilename=OmniTree-windows-x64-setup
Compression=lzma2/max
SolidCompression=yes
WizardStyle=modern
UninstallDisplayName=OmniTree
UninstallDisplayIcon={app}\omnitree.exe
SetupIconFile=..\..\assets\icons\omnitree.ico
CloseApplications=yes
RestartApplications=no

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked

[Files]
Source: "{#SourceExe}"; DestDir: "{app}"; DestName: "omnitree.exe"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\OmniTree"; Filename: "{app}\omnitree.exe"; Comment: "Disk space analyzer"
Name: "{autodesktop}\OmniTree"; Filename: "{app}\omnitree.exe"; Tasks: desktopicon

[Run]
; Interactive install: optional "Launch OmniTree" checkbox on the last page.
Filename: "{app}\omnitree.exe"; Description: "{cm:LaunchProgram,OmniTree}"; Flags: nowait postinstall skipifsilent shellexec
; In-app update: start the new version once the upgrade is done.
Filename: "{app}\omnitree.exe"; Flags: nowait shellexec runascurrentuser; Check: ShouldRelaunch

[Code]
function ShouldRelaunch: Boolean;
var
  I: Integer;
begin
  Result := False;
  for I := 1 to ParamCount do
    if CompareText(ParamStr(I), '/RELAUNCH') = 0 then
      Result := True;
end;
