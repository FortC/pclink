; PCLink Inno Setup 6 Installer Script

#define MyAppName "PCLink"
#define MyAppVersion "1.7.0"
#define MyAppPublisher "Caoyuhao"
#define MyAppURL "https://www.clblog.online"
#define MyAppExeName "pclink.exe"
#define MyAppDescription "局域网键鼠互通、剪切板与低延迟画面串流"

[Setup]
AppId={{D92A4C7E-8A51-4F92-9F3B-5E6C1D4A2B01}}
AppName={#MyAppName}
AppVersion={#MyAppVersion}
AppVerName={#MyAppName} v{#MyAppVersion} ({#MyAppDescription})
AppPublisher={#MyAppPublisher}
AppPublisherURL={#MyAppURL}
AppSupportURL=https://github.com/FortC/pclink/issues
AppUpdatesURL=https://github.com/FortC/pclink/releases
DefaultDirName={autopf}\{#MyAppName}
DefaultGroupName={#MyAppName}
AllowNoIcons=yes
PrivilegesRequired=admin
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
AppMutex=Local\PCLink_SingleInstance_Mutex_v1
CloseApplications=yes
RestartApplications=no
OutputDir=..\dist
OutputBaseFilename=PCLink_Setup_v{#MyAppVersion}
SetupIconFile=..\assets\icons\icon.ico
UninstallDisplayIcon={app}\{#MyAppExeName}
UninstallDisplayName={#MyAppName} ({#MyAppDescription})
Compression=lzma2/max
SolidCompression=yes
WizardStyle=modern
DisableProgramGroupPage=yes
UsedUserAreasWarning=no

[Languages]
Name: "chinesesimplified"; MessagesFile: "compiler:Default.isl,ChineseSimplified.isl"

[Tasks]
Name: "desktopicon"; Description: "创建桌面快捷方式"; GroupDescription: "快捷方式："
Name: "autostart"; Description: "开机自动启动 PCLink（后台静默最小化到系统托盘）"; GroupDescription: "系统集成（推荐）："
Name: "firewall"; Description: "自动放行 Windows 防火墙端口（TCP 45679, 45681, 45682 / UDP 45678, 45680）"; GroupDescription: "系统集成（推荐）："

[Files]
Source: "..\target\release\{#MyAppExeName}"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\README.md"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\{#MyAppName}"; Filename: "{app}\{#MyAppExeName}"; IconFilename: "{app}\{#MyAppExeName}"; Comment: "{#MyAppDescription}"
Name: "{autoprograms}\卸载 {#MyAppName}"; Filename: "{uninstallexe}"
Name: "{autodesktop}\{#MyAppName}"; Filename: "{app}\{#MyAppExeName}"; IconFilename: "{app}\{#MyAppExeName}"; Comment: "{#MyAppDescription}"; Tasks: desktopicon

[Registry]
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueType: string; ValueName: "PCLink"; ValueData: """{app}\{#MyAppExeName}"" --minimized"; Flags: uninsdeletevalue; Tasks: autostart

[Run]
Filename: "netsh.exe"; Parameters: "advfirewall firewall delete rule name=""PCLink App"""; Flags: runhidden; Tasks: firewall
Filename: "netsh.exe"; Parameters: "advfirewall firewall delete rule name=""PCLink Discovery"""; Flags: runhidden; Tasks: firewall
Filename: "netsh.exe"; Parameters: "advfirewall firewall delete rule name=""PCLink Control TCP"""; Flags: runhidden; Tasks: firewall
Filename: "netsh.exe"; Parameters: "advfirewall firewall delete rule name=""PCLink Mouse UDP"""; Flags: runhidden; Tasks: firewall
Filename: "netsh.exe"; Parameters: "advfirewall firewall delete rule name=""PCLink Bulk TCP"""; Flags: runhidden; Tasks: firewall
Filename: "netsh.exe"; Parameters: "advfirewall firewall delete rule name=""PCLink Stream TCP"""; Flags: runhidden; Tasks: firewall
Filename: "netsh.exe"; Parameters: "advfirewall firewall add rule name=""PCLink App"" dir=in action=allow program=""{app}\{#MyAppExeName}"" profile=private,domain,public"; Flags: runhidden; Tasks: firewall
Filename: "netsh.exe"; Parameters: "advfirewall firewall add rule name=""PCLink Discovery"" dir=in action=allow protocol=UDP localport=45678 profile=private,domain,public"; Flags: runhidden; Tasks: firewall
Filename: "netsh.exe"; Parameters: "advfirewall firewall add rule name=""PCLink Control TCP"" dir=in action=allow protocol=TCP localport=45679 profile=private,domain,public"; Flags: runhidden; Tasks: firewall
Filename: "netsh.exe"; Parameters: "advfirewall firewall add rule name=""PCLink Mouse UDP"" dir=in action=allow protocol=UDP localport=45680 profile=private,domain,public"; Flags: runhidden; Tasks: firewall
Filename: "netsh.exe"; Parameters: "advfirewall firewall add rule name=""PCLink Bulk TCP"" dir=in action=allow protocol=TCP localport=45681 profile=private,domain,public"; Flags: runhidden; Tasks: firewall
Filename: "netsh.exe"; Parameters: "advfirewall firewall add rule name=""PCLink Stream TCP"" dir=in action=allow protocol=TCP localport=45682 profile=private,domain,public"; Flags: runhidden; Tasks: firewall
Filename: "{app}\{#MyAppExeName}"; Description: "立即启动 {#MyAppName}"; Flags: nowait postinstall skipifsilent

[UninstallRun]
Filename: "netsh.exe"; Parameters: "advfirewall firewall delete rule name=""PCLink App"""; Flags: runhidden; RunOnceId: "RemovePCLinkFwApp"
Filename: "netsh.exe"; Parameters: "advfirewall firewall delete rule name=""PCLink Discovery"""; Flags: runhidden; RunOnceId: "RemovePCLinkFwDisc"
Filename: "netsh.exe"; Parameters: "advfirewall firewall delete rule name=""PCLink Control TCP"""; Flags: runhidden; RunOnceId: "RemovePCLinkFwTcp"
Filename: "netsh.exe"; Parameters: "advfirewall firewall delete rule name=""PCLink Mouse UDP"""; Flags: runhidden; RunOnceId: "RemovePCLinkFwUdp"
Filename: "netsh.exe"; Parameters: "advfirewall firewall delete rule name=""PCLink Bulk TCP"""; Flags: runhidden; RunOnceId: "RemovePCLinkFwBulk"
Filename: "netsh.exe"; Parameters: "advfirewall firewall delete rule name=""PCLink Stream TCP"""; Flags: runhidden; RunOnceId: "RemovePCLinkFwStream"

[Code]
procedure CloseRunningPCLink;
var
  ResultCode: Integer;
begin
  if CheckForMutexes('Local\PCLink_SingleInstance_Mutex_v1') then
  begin
    Exec(ExpandConstant('{sys}\taskkill.exe'), '/IM {#MyAppExeName}', '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
    Sleep(350);
    if CheckForMutexes('Local\PCLink_SingleInstance_Mutex_v1') then
    begin
      Exec(ExpandConstant('{sys}\taskkill.exe'), '/F /IM {#MyAppExeName}', '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
      Sleep(350);
    end;
  end;
end;

function InitializeSetup(): Boolean;
begin
  CloseRunningPCLink;
  Result := True;
end;

function InitializeUninstall(): Boolean;
begin
  CloseRunningPCLink;
  Result := True;
end;
