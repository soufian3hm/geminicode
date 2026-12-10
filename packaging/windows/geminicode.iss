; GeminiCode Windows installer (Inno Setup 6).
; One file: installs the app, the WebView2 runtime if missing, and GeminiCode's own browser.
#ifndef AppVersion
  #define AppVersion "0.0.0"
#endif

[Setup]
AppId={{6F1C2E4A-9B3D-4E7A-8C21-5D0F3A9B7E61}
AppName=GeminiCode
AppVersion={#AppVersion}
AppPublisher=GeminiCode contributors
AppPublisherURL=https://github.com/soufian3hm/geminicode
AppSupportURL=https://github.com/soufian3hm/geminicode/issues
DefaultDirName={localappdata}\Programs\GeminiCode
DefaultGroupName=GeminiCode
DisableProgramGroupPage=yes
PrivilegesRequired=lowest
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
OutputDir=..\..\dist
OutputBaseFilename=GeminiCode-{#AppVersion}-windows-x64-setup
Compression=lzma2/ultra64
SolidCompression=yes
WizardStyle=modern
UninstallDisplayIcon={app}\GeminiCode.exe
LicenseFile=..\..\LICENSE

[Tasks]
Name: "desktopicon"; Description: "Create a desktop shortcut"; GroupDescription: "Shortcuts:"

[Files]
Source: "..\..\dist\GeminiCode.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "MicrosoftEdgeWebview2Setup.exe"; DestDir: "{tmp}"; Flags: deleteafterinstall

[Icons]
Name: "{group}\GeminiCode"; Filename: "{app}\GeminiCode.exe"
Name: "{group}\Uninstall GeminiCode"; Filename: "{uninstallexe}"
Name: "{userdesktop}\GeminiCode"; Filename: "{app}\GeminiCode.exe"; Tasks: desktopicon

[Run]
Filename: "{tmp}\MicrosoftEdgeWebview2Setup.exe"; Parameters: "/silent /install"; StatusMsg: "Installing the Microsoft WebView2 runtime…"; Check: NeedsWebView2; Flags: waituntilterminated
Filename: "{app}\GeminiCode.exe"; Parameters: "--install-browser"; StatusMsg: "Downloading GeminiCode's browser (about 150 MB)…"; Flags: runhidden waituntilterminated
Filename: "{app}\GeminiCode.exe"; Description: "Launch GeminiCode"; Flags: nowait postinstall skipifsilent

[UninstallDelete]
Type: filesandordirs; Name: "{%USERPROFILE}\.geminicode\browser"

[Code]
function NeedsWebView2: Boolean;
var v: String;
begin
  Result := not (
    RegQueryStringValue(HKLM, 'SOFTWARE\WOW6432Node\Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}', 'pv', v) or
    RegQueryStringValue(HKCU, 'Software\Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}', 'pv', v));
  if not Result then Result := (v = '') or (v = '0.0.0.0');
end;
