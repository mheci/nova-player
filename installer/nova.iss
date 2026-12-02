#define SourceRoot GetEnv("NOVA_SOURCE_DIR")
#define StageDir GetEnv("NOVA_STAGE_DIR")

#ifndef AppVersion
  #error Define AppVersion with the ISCC /DAppVersion option.
#endif
#ifndef AppVersionFull
  #define AppVersionFull AppVersion
#endif
#ifndef FFmpegVersion
  #error Define FFmpegVersion from vendor/tools-manifest.json.
#endif
#ifndef MpvVersion
  #error Define MpvVersion from vendor/tools-manifest.json.
#endif
#ifndef YtdlpVersion
  #error Define YtdlpVersion from vendor/tools-manifest.json.
#endif
#ifndef RqbitVersion
  #error Define RqbitVersion from vendor/tools-manifest.json.
#endif
#if SourceRoot == ''
  #error Set NOVA_SOURCE_DIR to the repository root.
#endif
#if StageDir == ''
  #error Set NOVA_STAGE_DIR to the staged installer files.
#endif

[Setup]
AppId={{80A177B5-B21F-4C1F-9AD9-66659A48FFBC}}
AppName=Nova Player
AppVerName=Nova Player {#AppVersionFull}
AppVersion={#AppVersion}
AppPublisher=mheci
AppCopyright=Copyright (c) 2026 mheci
AppComments=Optional bundled FFmpeg {#FFmpegVersion}, mpv {#MpvVersion}, yt-dlp {#YtdlpVersion}, rqbit {#RqbitVersion}. Licenses when installed: {app}\licenses
DefaultDirName={autopf}\Nova Player
DefaultGroupName=Nova Player
SourceDir={#StageDir}
OutputDir={#SourceRoot}\dist
OutputBaseFilename=NovaPlayer-Setup-{#AppVersionFull}
SetupIconFile={#StageDir}\assets\nova.ico
LicenseFile={#StageDir}\LICENSE.txt
UninstallDisplayIcon={app}\assets\nova.ico
UninstallDisplayName=Nova Player
VersionInfoCompany=mheci
VersionInfoDescription=Nova Player Windows installer
VersionInfoProductName=Nova Player
VersionInfoProductVersion={#AppVersion}
VersionInfoVersion={#AppVersion}
WizardStyle=modern
Compression=lzma2/ultra64
SolidCompression=yes
LZMAUseSeparateProcess=yes
MinVersion=10.0
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
PrivilegesRequired=lowest
PrivilegesRequiredOverridesAllowed=dialog commandline
UsePreviousAppDir=yes
UsePreviousPrivileges=yes
UsePreviousTasks=yes
CreateUninstallRegKey=yes
UninstallLogMode=append
DirExistsWarning=auto
AllowNoIcons=yes
; CloseApplications uses Windows Restart Manager for the app and bundled tools.
CloseApplications=yes
RestartApplications=yes
CloseApplicationsFilter=*.exe,*.dll

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "startmenu"; Description: "Create a &Start Menu shortcut"; GroupDescription: "Shortcuts"
Name: "desktopicon"; Description: "Create a &desktop shortcut"; GroupDescription: "Shortcuts"; Flags: unchecked
Name: "associate"; Description: "&Associate media files with Nova Player"; GroupDescription: "Shell integration"; Flags: unchecked
Name: "contextmenu"; Description: "Add ""Play with Nova Player"" to supported files"; GroupDescription: "Shell integration"; Flags: unchecked
Name: "startup"; Description: "Run Nova Player at &sign-in"; GroupDescription: "Startup"; Flags: unchecked
Name: "bundledtools"; Description: "Install bundled &playback tools"; GroupDescription: "Runtime tools"

[Files]
Source: "nova-player.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "README.md"; DestDir: "{app}"; Flags: ignoreversion
Source: "LICENSE.txt"; DestDir: "{app}"; Flags: ignoreversion
Source: "NOTICE"; DestDir: "{app}"; Flags: ignoreversion
Source: "THIRD-PARTY.md"; DestDir: "{app}"; Flags: ignoreversion
Source: "assets\*"; DestDir: "{app}\assets"; Flags: ignoreversion recursesubdirs createallsubdirs
Source: "tools\*"; DestDir: "{app}\tools"; Flags: ignoreversion recursesubdirs createallsubdirs; Tasks: bundledtools
Source: "licenses\*"; DestDir: "{app}\licenses"; Flags: ignoreversion recursesubdirs createallsubdirs; Tasks: bundledtools

[Icons]
Name: "{group}\Nova Player"; Filename: "{app}\nova-player.exe"; WorkingDir: "{app}"; IconFilename: "{app}\assets\nova.ico"; Tasks: startmenu
Name: "{autodesktop}\Nova Player"; Filename: "{app}\nova-player.exe"; WorkingDir: "{app}"; IconFilename: "{app}\assets\nova.ico"; Tasks: desktopicon

[Registry]
; ProgIDs are available to Windows but do not replace an existing default handler.
Root: HKA; Subkey: "Software\Classes\NovaPlayer.Video"; ValueType: string; ValueName: ""; ValueData: "Nova Video File"; Tasks: associate; Flags: uninsdeletekey
Root: HKA; Subkey: "Software\Classes\NovaPlayer.Video\DefaultIcon"; ValueType: string; ValueName: ""; ValueData: "{app}\nova-player.exe,0"; Tasks: associate
Root: HKA; Subkey: "Software\Classes\NovaPlayer.Video"; ValueType: string; ValueName: "FriendlyTypeName"; ValueData: "Nova Video File"; Tasks: associate
Root: HKA; Subkey: "Software\Classes\NovaPlayer.Video"; ValueType: string; ValueName: "FriendlyAppName"; ValueData: "Nova Player"; Tasks: associate
Root: HKA; Subkey: "Software\Classes\NovaPlayer.Video\Application"; ValueType: string; ValueName: "ApplicationName"; ValueData: "Nova Player"; Tasks: associate
Root: HKA; Subkey: "Software\Classes\NovaPlayer.Video\Application"; ValueType: string; ValueName: "ApplicationCompany"; ValueData: "mheci"; Tasks: associate
Root: HKA; Subkey: "Software\Classes\NovaPlayer.Video\Application"; ValueType: string; ValueName: "ApplicationIcon"; ValueData: "{app}\nova-player.exe,0"; Tasks: associate
Root: HKA; Subkey: "Software\Classes\NovaPlayer.Video\shell\open\command"; ValueType: string; ValueName: ""; ValueData: """{app}\nova-player.exe"" ""%1"""; Tasks: associate
Root: HKA; Subkey: "Software\Classes\NovaPlayer.Audio"; ValueType: string; ValueName: ""; ValueData: "Nova Audio File"; Tasks: associate; Flags: uninsdeletekey
Root: HKA; Subkey: "Software\Classes\NovaPlayer.Audio\DefaultIcon"; ValueType: string; ValueName: ""; ValueData: "{app}\nova-player.exe,0"; Tasks: associate
Root: HKA; Subkey: "Software\Classes\NovaPlayer.Audio"; ValueType: string; ValueName: "FriendlyTypeName"; ValueData: "Nova Audio File"; Tasks: associate
Root: HKA; Subkey: "Software\Classes\NovaPlayer.Audio"; ValueType: string; ValueName: "FriendlyAppName"; ValueData: "Nova Player"; Tasks: associate
Root: HKA; Subkey: "Software\Classes\NovaPlayer.Audio\Application"; ValueType: string; ValueName: "ApplicationName"; ValueData: "Nova Player"; Tasks: associate
Root: HKA; Subkey: "Software\Classes\NovaPlayer.Audio\Application"; ValueType: string; ValueName: "ApplicationCompany"; ValueData: "mheci"; Tasks: associate
Root: HKA; Subkey: "Software\Classes\NovaPlayer.Audio\Application"; ValueType: string; ValueName: "ApplicationIcon"; ValueData: "{app}\nova-player.exe,0"; Tasks: associate
Root: HKA; Subkey: "Software\Classes\NovaPlayer.Audio\shell\open\command"; ValueType: string; ValueName: ""; ValueData: """{app}\nova-player.exe"" ""%1"""; Tasks: associate
Root: HKA; Subkey: "Software\Classes\NovaPlayer.Playlist"; ValueType: string; ValueName: ""; ValueData: "Nova Playlist File"; Tasks: associate; Flags: uninsdeletekey
Root: HKA; Subkey: "Software\Classes\NovaPlayer.Playlist\DefaultIcon"; ValueType: string; ValueName: ""; ValueData: "{app}\nova-player.exe,0"; Tasks: associate
Root: HKA; Subkey: "Software\Classes\NovaPlayer.Playlist"; ValueType: string; ValueName: "FriendlyTypeName"; ValueData: "Nova Playlist File"; Tasks: associate
Root: HKA; Subkey: "Software\Classes\NovaPlayer.Playlist"; ValueType: string; ValueName: "FriendlyAppName"; ValueData: "Nova Player"; Tasks: associate
Root: HKA; Subkey: "Software\Classes\NovaPlayer.Playlist\Application"; ValueType: string; ValueName: "ApplicationName"; ValueData: "Nova Player"; Tasks: associate
Root: HKA; Subkey: "Software\Classes\NovaPlayer.Playlist\Application"; ValueType: string; ValueName: "ApplicationCompany"; ValueData: "mheci"; Tasks: associate
Root: HKA; Subkey: "Software\Classes\NovaPlayer.Playlist\Application"; ValueType: string; ValueName: "ApplicationIcon"; ValueData: "{app}\nova-player.exe,0"; Tasks: associate
Root: HKA; Subkey: "Software\Classes\NovaPlayer.Playlist\shell\open\command"; ValueType: string; ValueName: ""; ValueData: """{app}\nova-player.exe"" ""%1"""; Tasks: associate

; The nova:// scheme uses the same quoted "%1" argv shape as file associations.
Root: HKA; Subkey: "Software\Classes\nova"; ValueType: string; ValueName: ""; ValueData: "Nova Player URL"; Tasks: associate; Flags: uninsdeletekey
Root: HKA; Subkey: "Software\Classes\nova"; ValueType: string; ValueName: "URL Protocol"; ValueData: ""; Tasks: associate
Root: HKA; Subkey: "Software\Classes\nova\DefaultIcon"; ValueType: string; ValueName: ""; ValueData: "{app}\nova-player.exe,0"; Tasks: associate
Root: HKA; Subkey: "Software\Classes\nova\shell\open\command"; ValueType: string; ValueName: ""; ValueData: """{app}\nova-player.exe"" ""%1"""; Tasks: associate

; Optional per-user Run value. Root HKCU avoids an admin requirement and
; uninsdeletevalue leaves other Run entries untouched.
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueType: string; ValueName: "NovaPlayer"; ValueData: """{app}\nova-player.exe"""; Tasks: startup; Flags: uninsdeletevalue

; Default Programs registration. Windows still asks the user to choose Nova in Settings.
Root: HKA; Subkey: "Software\NovaPlayer"; ValueType: none; Tasks: associate; Flags: uninsdeletekeyifempty
Root: HKA; Subkey: "Software\NovaPlayer\Capabilities"; ValueType: none; Tasks: associate; Flags: uninsdeletekey
Root: HKA; Subkey: "Software\NovaPlayer\Capabilities"; ValueType: string; ValueName: "ApplicationName"; ValueData: "Nova Player"; Tasks: associate
Root: HKA; Subkey: "Software\NovaPlayer\Capabilities"; ValueType: string; ValueName: "ApplicationDescription"; ValueData: "Play video and audio files"; Tasks: associate
Root: HKA; Subkey: "Software\NovaPlayer\Capabilities\FileAssociations"; ValueType: none; Tasks: associate; Flags: uninsdeletekey
Root: HKA; Subkey: "Software\RegisteredApplications"; ValueType: string; ValueName: "NovaPlayer"; ValueData: "Software\NovaPlayer\Capabilities"; Tasks: associate; Flags: uninsdeletevalue

; Canonical "Open with" application entry: Windows shows this name and icon
; instead of the executable file name.
Root: HKA; Subkey: "Software\Classes\Applications\nova-player.exe"; ValueType: string; ValueName: ""; ValueData: "Nova Player"; Tasks: associate; Flags: uninsdeletekey
Root: HKA; Subkey: "Software\Classes\Applications\nova-player.exe"; ValueType: string; ValueName: "FriendlyAppName"; ValueData: "Nova Player"; Tasks: associate
Root: HKA; Subkey: "Software\Classes\Applications\nova-player.exe"; ValueType: string; ValueName: "ApplicationCompany"; ValueData: "mheci"; Tasks: associate
Root: HKA; Subkey: "Software\Classes\Applications\nova-player.exe\DefaultIcon"; ValueType: string; ValueName: ""; ValueData: "{app}\nova-player.exe,0"; Tasks: associate
Root: HKA; Subkey: "Software\Classes\Applications\nova-player.exe\shell\open\command"; ValueType: string; ValueName: ""; ValueData: """{app}\nova-player.exe"" ""%1"""; Tasks: associate
Root: HKA; Subkey: "Software\Classes\Applications\nova-player.exe\SupportedTypes"; ValueType: string; ValueName: ".mp4"; ValueData: ""; Tasks: associate
Root: HKA; Subkey: "Software\Classes\Applications\nova-player.exe\SupportedTypes"; ValueType: string; ValueName: ".mkv"; ValueData: ""; Tasks: associate
Root: HKA; Subkey: "Software\Classes\Applications\nova-player.exe\SupportedTypes"; ValueType: string; ValueName: ".avi"; ValueData: ""; Tasks: associate
Root: HKA; Subkey: "Software\Classes\Applications\nova-player.exe\SupportedTypes"; ValueType: string; ValueName: ".webm"; ValueData: ""; Tasks: associate
Root: HKA; Subkey: "Software\Classes\Applications\nova-player.exe\SupportedTypes"; ValueType: string; ValueName: ".mov"; ValueData: ""; Tasks: associate
Root: HKA; Subkey: "Software\Classes\Applications\nova-player.exe\SupportedTypes"; ValueType: string; ValueName: ".m4v"; ValueData: ""; Tasks: associate
Root: HKA; Subkey: "Software\Classes\Applications\nova-player.exe\SupportedTypes"; ValueType: string; ValueName: ".mp3"; ValueData: ""; Tasks: associate
Root: HKA; Subkey: "Software\Classes\Applications\nova-player.exe\SupportedTypes"; ValueType: string; ValueName: ".flac"; ValueData: ""; Tasks: associate
Root: HKA; Subkey: "Software\Classes\Applications\nova-player.exe\SupportedTypes"; ValueType: string; ValueName: ".wav"; ValueData: ""; Tasks: associate
Root: HKA; Subkey: "Software\Classes\Applications\nova-player.exe\SupportedTypes"; ValueType: string; ValueName: ".ogg"; ValueData: ""; Tasks: associate
Root: HKA; Subkey: "Software\Classes\Applications\nova-player.exe\SupportedTypes"; ValueType: string; ValueName: ".m3u"; ValueData: ""; Tasks: associate
Root: HKA; Subkey: "Software\Classes\Applications\nova-player.exe\SupportedTypes"; ValueType: string; ValueName: ".m3u8"; ValueData: ""; Tasks: associate

; Video OpenWithProgids entries.
Root: HKA; Subkey: "Software\Classes\.mp4\OpenWithProgids"; ValueType: string; ValueName: "NovaPlayer.Video"; ValueData: ""; Tasks: associate; Flags: uninsdeletevalue uninsdeletekeyifempty
Root: HKA; Subkey: "Software\Classes\.mkv\OpenWithProgids"; ValueType: string; ValueName: "NovaPlayer.Video"; ValueData: ""; Tasks: associate; Flags: uninsdeletevalue uninsdeletekeyifempty
Root: HKA; Subkey: "Software\Classes\.webm\OpenWithProgids"; ValueType: string; ValueName: "NovaPlayer.Video"; ValueData: ""; Tasks: associate; Flags: uninsdeletevalue uninsdeletekeyifempty
Root: HKA; Subkey: "Software\Classes\.avi\OpenWithProgids"; ValueType: string; ValueName: "NovaPlayer.Video"; ValueData: ""; Tasks: associate; Flags: uninsdeletevalue uninsdeletekeyifempty
Root: HKA; Subkey: "Software\Classes\.mov\OpenWithProgids"; ValueType: string; ValueName: "NovaPlayer.Video"; ValueData: ""; Tasks: associate; Flags: uninsdeletevalue uninsdeletekeyifempty
Root: HKA; Subkey: "Software\Classes\.m4v\OpenWithProgids"; ValueType: string; ValueName: "NovaPlayer.Video"; ValueData: ""; Tasks: associate; Flags: uninsdeletevalue uninsdeletekeyifempty
Root: HKA; Subkey: "Software\Classes\.mpg\OpenWithProgids"; ValueType: string; ValueName: "NovaPlayer.Video"; ValueData: ""; Tasks: associate; Flags: uninsdeletevalue uninsdeletekeyifempty
Root: HKA; Subkey: "Software\Classes\.mpeg\OpenWithProgids"; ValueType: string; ValueName: "NovaPlayer.Video"; ValueData: ""; Tasks: associate; Flags: uninsdeletevalue uninsdeletekeyifempty
Root: HKA; Subkey: "Software\Classes\.ts\OpenWithProgids"; ValueType: string; ValueName: "NovaPlayer.Video"; ValueData: ""; Tasks: associate; Flags: uninsdeletevalue uninsdeletekeyifempty
Root: HKA; Subkey: "Software\Classes\.m2ts\OpenWithProgids"; ValueType: string; ValueName: "NovaPlayer.Video"; ValueData: ""; Tasks: associate; Flags: uninsdeletevalue uninsdeletekeyifempty
Root: HKA; Subkey: "Software\Classes\.mts\OpenWithProgids"; ValueType: string; ValueName: "NovaPlayer.Video"; ValueData: ""; Tasks: associate; Flags: uninsdeletevalue uninsdeletekeyifempty
Root: HKA; Subkey: "Software\Classes\.vob\OpenWithProgids"; ValueType: string; ValueName: "NovaPlayer.Video"; ValueData: ""; Tasks: associate; Flags: uninsdeletevalue uninsdeletekeyifempty
Root: HKA; Subkey: "Software\Classes\.wmv\OpenWithProgids"; ValueType: string; ValueName: "NovaPlayer.Video"; ValueData: ""; Tasks: associate; Flags: uninsdeletevalue uninsdeletekeyifempty
Root: HKA; Subkey: "Software\Classes\.flv\OpenWithProgids"; ValueType: string; ValueName: "NovaPlayer.Video"; ValueData: ""; Tasks: associate; Flags: uninsdeletevalue uninsdeletekeyifempty
Root: HKA; Subkey: "Software\Classes\.f4v\OpenWithProgids"; ValueType: string; ValueName: "NovaPlayer.Video"; ValueData: ""; Tasks: associate; Flags: uninsdeletevalue uninsdeletekeyifempty
Root: HKA; Subkey: "Software\Classes\.3gp\OpenWithProgids"; ValueType: string; ValueName: "NovaPlayer.Video"; ValueData: ""; Tasks: associate; Flags: uninsdeletevalue uninsdeletekeyifempty
Root: HKA; Subkey: "Software\Classes\.ogv\OpenWithProgids"; ValueType: string; ValueName: "NovaPlayer.Video"; ValueData: ""; Tasks: associate; Flags: uninsdeletevalue uninsdeletekeyifempty
Root: HKA; Subkey: "Software\Classes\.rm\OpenWithProgids"; ValueType: string; ValueName: "NovaPlayer.Video"; ValueData: ""; Tasks: associate; Flags: uninsdeletevalue uninsdeletekeyifempty
Root: HKA; Subkey: "Software\Classes\.rmvb\OpenWithProgids"; ValueType: string; ValueName: "NovaPlayer.Video"; ValueData: ""; Tasks: associate; Flags: uninsdeletevalue uninsdeletekeyifempty
Root: HKA; Subkey: "Software\Classes\.asf\OpenWithProgids"; ValueType: string; ValueName: "NovaPlayer.Video"; ValueData: ""; Tasks: associate; Flags: uninsdeletevalue uninsdeletekeyifempty
Root: HKA; Subkey: "Software\Classes\.divx\OpenWithProgids"; ValueType: string; ValueName: "NovaPlayer.Video"; ValueData: ""; Tasks: associate; Flags: uninsdeletevalue uninsdeletekeyifempty
Root: HKA; Subkey: "Software\Classes\.mxf\OpenWithProgids"; ValueType: string; ValueName: "NovaPlayer.Video"; ValueData: ""; Tasks: associate; Flags: uninsdeletevalue uninsdeletekeyifempty
Root: HKA; Subkey: "Software\Classes\.nut\OpenWithProgids"; ValueType: string; ValueName: "NovaPlayer.Video"; ValueData: ""; Tasks: associate; Flags: uninsdeletevalue uninsdeletekeyifempty
Root: HKA; Subkey: "Software\Classes\.gif\OpenWithProgids"; ValueType: string; ValueName: "NovaPlayer.Video"; ValueData: ""; Tasks: associate; Flags: uninsdeletevalue uninsdeletekeyifempty

; Playlist OpenWithProgids entries.
Root: HKA; Subkey: "Software\Classes\.m3u\OpenWithProgids"; ValueType: string; ValueName: "NovaPlayer.Playlist"; ValueData: ""; Tasks: associate; Flags: uninsdeletevalue uninsdeletekeyifempty
Root: HKA; Subkey: "Software\Classes\.m3u8\OpenWithProgids"; ValueType: string; ValueName: "NovaPlayer.Playlist"; ValueData: ""; Tasks: associate; Flags: uninsdeletevalue uninsdeletekeyifempty

; Audio OpenWithProgids entries.
Root: HKA; Subkey: "Software\Classes\.mp3\OpenWithProgids"; ValueType: string; ValueName: "NovaPlayer.Audio"; ValueData: ""; Tasks: associate; Flags: uninsdeletevalue uninsdeletekeyifempty
Root: HKA; Subkey: "Software\Classes\.flac\OpenWithProgids"; ValueType: string; ValueName: "NovaPlayer.Audio"; ValueData: ""; Tasks: associate; Flags: uninsdeletevalue uninsdeletekeyifempty
Root: HKA; Subkey: "Software\Classes\.ogg\OpenWithProgids"; ValueType: string; ValueName: "NovaPlayer.Audio"; ValueData: ""; Tasks: associate; Flags: uninsdeletevalue uninsdeletekeyifempty
Root: HKA; Subkey: "Software\Classes\.oga\OpenWithProgids"; ValueType: string; ValueName: "NovaPlayer.Audio"; ValueData: ""; Tasks: associate; Flags: uninsdeletevalue uninsdeletekeyifempty
Root: HKA; Subkey: "Software\Classes\.opus\OpenWithProgids"; ValueType: string; ValueName: "NovaPlayer.Audio"; ValueData: ""; Tasks: associate; Flags: uninsdeletevalue uninsdeletekeyifempty
Root: HKA; Subkey: "Software\Classes\.wav\OpenWithProgids"; ValueType: string; ValueName: "NovaPlayer.Audio"; ValueData: ""; Tasks: associate; Flags: uninsdeletevalue uninsdeletekeyifempty
Root: HKA; Subkey: "Software\Classes\.wma\OpenWithProgids"; ValueType: string; ValueName: "NovaPlayer.Audio"; ValueData: ""; Tasks: associate; Flags: uninsdeletevalue uninsdeletekeyifempty
Root: HKA; Subkey: "Software\Classes\.m4a\OpenWithProgids"; ValueType: string; ValueName: "NovaPlayer.Audio"; ValueData: ""; Tasks: associate; Flags: uninsdeletevalue uninsdeletekeyifempty
Root: HKA; Subkey: "Software\Classes\.aac\OpenWithProgids"; ValueType: string; ValueName: "NovaPlayer.Audio"; ValueData: ""; Tasks: associate; Flags: uninsdeletevalue uninsdeletekeyifempty
Root: HKA; Subkey: "Software\Classes\.aiff\OpenWithProgids"; ValueType: string; ValueName: "NovaPlayer.Audio"; ValueData: ""; Tasks: associate; Flags: uninsdeletevalue uninsdeletekeyifempty
Root: HKA; Subkey: "Software\Classes\.aif\OpenWithProgids"; ValueType: string; ValueName: "NovaPlayer.Audio"; ValueData: ""; Tasks: associate; Flags: uninsdeletevalue uninsdeletekeyifempty
Root: HKA; Subkey: "Software\Classes\.ape\OpenWithProgids"; ValueType: string; ValueName: "NovaPlayer.Audio"; ValueData: ""; Tasks: associate; Flags: uninsdeletevalue uninsdeletekeyifempty
Root: HKA; Subkey: "Software\Classes\.wv\OpenWithProgids"; ValueType: string; ValueName: "NovaPlayer.Audio"; ValueData: ""; Tasks: associate; Flags: uninsdeletevalue uninsdeletekeyifempty
Root: HKA; Subkey: "Software\Classes\.tta\OpenWithProgids"; ValueType: string; ValueName: "NovaPlayer.Audio"; ValueData: ""; Tasks: associate; Flags: uninsdeletevalue uninsdeletekeyifempty
Root: HKA; Subkey: "Software\Classes\.ac3\OpenWithProgids"; ValueType: string; ValueName: "NovaPlayer.Audio"; ValueData: ""; Tasks: associate; Flags: uninsdeletevalue uninsdeletekeyifempty
Root: HKA; Subkey: "Software\Classes\.dts\OpenWithProgids"; ValueType: string; ValueName: "NovaPlayer.Audio"; ValueData: ""; Tasks: associate; Flags: uninsdeletevalue uninsdeletekeyifempty
Root: HKA; Subkey: "Software\Classes\.mka\OpenWithProgids"; ValueType: string; ValueName: "NovaPlayer.Audio"; ValueData: ""; Tasks: associate; Flags: uninsdeletevalue uninsdeletekeyifempty
Root: HKA; Subkey: "Software\Classes\.au\OpenWithProgids"; ValueType: string; ValueName: "NovaPlayer.Audio"; ValueData: ""; Tasks: associate; Flags: uninsdeletevalue uninsdeletekeyifempty
Root: HKA; Subkey: "Software\Classes\.amr\OpenWithProgids"; ValueType: string; ValueName: "NovaPlayer.Audio"; ValueData: ""; Tasks: associate; Flags: uninsdeletevalue uninsdeletekeyifempty

; Default Programs capability mappings.
Root: HKA; Subkey: "Software\NovaPlayer\Capabilities\FileAssociations"; ValueType: string; ValueName: ".mp4"; ValueData: "NovaPlayer.Video"; Tasks: associate
Root: HKA; Subkey: "Software\NovaPlayer\Capabilities\FileAssociations"; ValueType: string; ValueName: ".mkv"; ValueData: "NovaPlayer.Video"; Tasks: associate
Root: HKA; Subkey: "Software\NovaPlayer\Capabilities\FileAssociations"; ValueType: string; ValueName: ".webm"; ValueData: "NovaPlayer.Video"; Tasks: associate
Root: HKA; Subkey: "Software\NovaPlayer\Capabilities\FileAssociations"; ValueType: string; ValueName: ".avi"; ValueData: "NovaPlayer.Video"; Tasks: associate
Root: HKA; Subkey: "Software\NovaPlayer\Capabilities\FileAssociations"; ValueType: string; ValueName: ".mov"; ValueData: "NovaPlayer.Video"; Tasks: associate
Root: HKA; Subkey: "Software\NovaPlayer\Capabilities\FileAssociations"; ValueType: string; ValueName: ".m4v"; ValueData: "NovaPlayer.Video"; Tasks: associate
Root: HKA; Subkey: "Software\NovaPlayer\Capabilities\FileAssociations"; ValueType: string; ValueName: ".mpg"; ValueData: "NovaPlayer.Video"; Tasks: associate
Root: HKA; Subkey: "Software\NovaPlayer\Capabilities\FileAssociations"; ValueType: string; ValueName: ".mpeg"; ValueData: "NovaPlayer.Video"; Tasks: associate
Root: HKA; Subkey: "Software\NovaPlayer\Capabilities\FileAssociations"; ValueType: string; ValueName: ".ts"; ValueData: "NovaPlayer.Video"; Tasks: associate
Root: HKA; Subkey: "Software\NovaPlayer\Capabilities\FileAssociations"; ValueType: string; ValueName: ".m2ts"; ValueData: "NovaPlayer.Video"; Tasks: associate
Root: HKA; Subkey: "Software\NovaPlayer\Capabilities\FileAssociations"; ValueType: string; ValueName: ".mts"; ValueData: "NovaPlayer.Video"; Tasks: associate
Root: HKA; Subkey: "Software\NovaPlayer\Capabilities\FileAssociations"; ValueType: string; ValueName: ".vob"; ValueData: "NovaPlayer.Video"; Tasks: associate
Root: HKA; Subkey: "Software\NovaPlayer\Capabilities\FileAssociations"; ValueType: string; ValueName: ".wmv"; ValueData: "NovaPlayer.Video"; Tasks: associate
Root: HKA; Subkey: "Software\NovaPlayer\Capabilities\FileAssociations"; ValueType: string; ValueName: ".flv"; ValueData: "NovaPlayer.Video"; Tasks: associate
Root: HKA; Subkey: "Software\NovaPlayer\Capabilities\FileAssociations"; ValueType: string; ValueName: ".f4v"; ValueData: "NovaPlayer.Video"; Tasks: associate
Root: HKA; Subkey: "Software\NovaPlayer\Capabilities\FileAssociations"; ValueType: string; ValueName: ".3gp"; ValueData: "NovaPlayer.Video"; Tasks: associate
Root: HKA; Subkey: "Software\NovaPlayer\Capabilities\FileAssociations"; ValueType: string; ValueName: ".ogv"; ValueData: "NovaPlayer.Video"; Tasks: associate
Root: HKA; Subkey: "Software\NovaPlayer\Capabilities\FileAssociations"; ValueType: string; ValueName: ".rm"; ValueData: "NovaPlayer.Video"; Tasks: associate
Root: HKA; Subkey: "Software\NovaPlayer\Capabilities\FileAssociations"; ValueType: string; ValueName: ".rmvb"; ValueData: "NovaPlayer.Video"; Tasks: associate
Root: HKA; Subkey: "Software\NovaPlayer\Capabilities\FileAssociations"; ValueType: string; ValueName: ".asf"; ValueData: "NovaPlayer.Video"; Tasks: associate
Root: HKA; Subkey: "Software\NovaPlayer\Capabilities\FileAssociations"; ValueType: string; ValueName: ".divx"; ValueData: "NovaPlayer.Video"; Tasks: associate
Root: HKA; Subkey: "Software\NovaPlayer\Capabilities\FileAssociations"; ValueType: string; ValueName: ".mxf"; ValueData: "NovaPlayer.Video"; Tasks: associate
Root: HKA; Subkey: "Software\NovaPlayer\Capabilities\FileAssociations"; ValueType: string; ValueName: ".nut"; ValueData: "NovaPlayer.Video"; Tasks: associate
Root: HKA; Subkey: "Software\NovaPlayer\Capabilities\FileAssociations"; ValueType: string; ValueName: ".gif"; ValueData: "NovaPlayer.Video"; Tasks: associate
Root: HKA; Subkey: "Software\NovaPlayer\Capabilities\FileAssociations"; ValueType: string; ValueName: ".m3u"; ValueData: "NovaPlayer.Playlist"; Tasks: associate
Root: HKA; Subkey: "Software\NovaPlayer\Capabilities\FileAssociations"; ValueType: string; ValueName: ".m3u8"; ValueData: "NovaPlayer.Playlist"; Tasks: associate
Root: HKA; Subkey: "Software\NovaPlayer\Capabilities\FileAssociations"; ValueType: string; ValueName: ".mp3"; ValueData: "NovaPlayer.Audio"; Tasks: associate
Root: HKA; Subkey: "Software\NovaPlayer\Capabilities\FileAssociations"; ValueType: string; ValueName: ".flac"; ValueData: "NovaPlayer.Audio"; Tasks: associate
Root: HKA; Subkey: "Software\NovaPlayer\Capabilities\FileAssociations"; ValueType: string; ValueName: ".ogg"; ValueData: "NovaPlayer.Audio"; Tasks: associate
Root: HKA; Subkey: "Software\NovaPlayer\Capabilities\FileAssociations"; ValueType: string; ValueName: ".oga"; ValueData: "NovaPlayer.Audio"; Tasks: associate
Root: HKA; Subkey: "Software\NovaPlayer\Capabilities\FileAssociations"; ValueType: string; ValueName: ".opus"; ValueData: "NovaPlayer.Audio"; Tasks: associate
Root: HKA; Subkey: "Software\NovaPlayer\Capabilities\FileAssociations"; ValueType: string; ValueName: ".wav"; ValueData: "NovaPlayer.Audio"; Tasks: associate
Root: HKA; Subkey: "Software\NovaPlayer\Capabilities\FileAssociations"; ValueType: string; ValueName: ".wma"; ValueData: "NovaPlayer.Audio"; Tasks: associate
Root: HKA; Subkey: "Software\NovaPlayer\Capabilities\FileAssociations"; ValueType: string; ValueName: ".m4a"; ValueData: "NovaPlayer.Audio"; Tasks: associate
Root: HKA; Subkey: "Software\NovaPlayer\Capabilities\FileAssociations"; ValueType: string; ValueName: ".aac"; ValueData: "NovaPlayer.Audio"; Tasks: associate
Root: HKA; Subkey: "Software\NovaPlayer\Capabilities\FileAssociations"; ValueType: string; ValueName: ".aiff"; ValueData: "NovaPlayer.Audio"; Tasks: associate
Root: HKA; Subkey: "Software\NovaPlayer\Capabilities\FileAssociations"; ValueType: string; ValueName: ".aif"; ValueData: "NovaPlayer.Audio"; Tasks: associate
Root: HKA; Subkey: "Software\NovaPlayer\Capabilities\FileAssociations"; ValueType: string; ValueName: ".ape"; ValueData: "NovaPlayer.Audio"; Tasks: associate
Root: HKA; Subkey: "Software\NovaPlayer\Capabilities\FileAssociations"; ValueType: string; ValueName: ".wv"; ValueData: "NovaPlayer.Audio"; Tasks: associate
Root: HKA; Subkey: "Software\NovaPlayer\Capabilities\FileAssociations"; ValueType: string; ValueName: ".tta"; ValueData: "NovaPlayer.Audio"; Tasks: associate
Root: HKA; Subkey: "Software\NovaPlayer\Capabilities\FileAssociations"; ValueType: string; ValueName: ".ac3"; ValueData: "NovaPlayer.Audio"; Tasks: associate
Root: HKA; Subkey: "Software\NovaPlayer\Capabilities\FileAssociations"; ValueType: string; ValueName: ".dts"; ValueData: "NovaPlayer.Audio"; Tasks: associate
Root: HKA; Subkey: "Software\NovaPlayer\Capabilities\FileAssociations"; ValueType: string; ValueName: ".mka"; ValueData: "NovaPlayer.Audio"; Tasks: associate
Root: HKA; Subkey: "Software\NovaPlayer\Capabilities\FileAssociations"; ValueType: string; ValueName: ".au"; ValueData: "NovaPlayer.Audio"; Tasks: associate
Root: HKA; Subkey: "Software\NovaPlayer\Capabilities\FileAssociations"; ValueType: string; ValueName: ".amr"; ValueData: "NovaPlayer.Audio"; Tasks: associate

; Extension-specific context-menu entries.
Root: HKA; Subkey: "Software\Classes\SystemFileAssociations\.mp4\shell\NovaPlayer"; ValueType: string; ValueName: ""; ValueData: "Play with Nova Player"; Tasks: contextmenu; Flags: uninsdeletekey
Root: HKA; Subkey: "Software\Classes\SystemFileAssociations\.mp4\shell\NovaPlayer\command"; ValueType: string; ValueName: ""; ValueData: """{app}\nova-player.exe"" ""%1"""; Tasks: contextmenu
Root: HKA; Subkey: "Software\Classes\SystemFileAssociations\.mkv\shell\NovaPlayer"; ValueType: string; ValueName: ""; ValueData: "Play with Nova Player"; Tasks: contextmenu; Flags: uninsdeletekey
Root: HKA; Subkey: "Software\Classes\SystemFileAssociations\.mkv\shell\NovaPlayer\command"; ValueType: string; ValueName: ""; ValueData: """{app}\nova-player.exe"" ""%1"""; Tasks: contextmenu
Root: HKA; Subkey: "Software\Classes\SystemFileAssociations\.webm\shell\NovaPlayer"; ValueType: string; ValueName: ""; ValueData: "Play with Nova Player"; Tasks: contextmenu; Flags: uninsdeletekey
Root: HKA; Subkey: "Software\Classes\SystemFileAssociations\.webm\shell\NovaPlayer\command"; ValueType: string; ValueName: ""; ValueData: """{app}\nova-player.exe"" ""%1"""; Tasks: contextmenu
Root: HKA; Subkey: "Software\Classes\SystemFileAssociations\.avi\shell\NovaPlayer"; ValueType: string; ValueName: ""; ValueData: "Play with Nova Player"; Tasks: contextmenu; Flags: uninsdeletekey
Root: HKA; Subkey: "Software\Classes\SystemFileAssociations\.avi\shell\NovaPlayer\command"; ValueType: string; ValueName: ""; ValueData: """{app}\nova-player.exe"" ""%1"""; Tasks: contextmenu
Root: HKA; Subkey: "Software\Classes\SystemFileAssociations\.mov\shell\NovaPlayer"; ValueType: string; ValueName: ""; ValueData: "Play with Nova Player"; Tasks: contextmenu; Flags: uninsdeletekey
Root: HKA; Subkey: "Software\Classes\SystemFileAssociations\.mov\shell\NovaPlayer\command"; ValueType: string; ValueName: ""; ValueData: """{app}\nova-player.exe"" ""%1"""; Tasks: contextmenu
Root: HKA; Subkey: "Software\Classes\SystemFileAssociations\.m4v\shell\NovaPlayer"; ValueType: string; ValueName: ""; ValueData: "Play with Nova Player"; Tasks: contextmenu; Flags: uninsdeletekey
Root: HKA; Subkey: "Software\Classes\SystemFileAssociations\.m4v\shell\NovaPlayer\command"; ValueType: string; ValueName: ""; ValueData: """{app}\nova-player.exe"" ""%1"""; Tasks: contextmenu
Root: HKA; Subkey: "Software\Classes\SystemFileAssociations\.mpg\shell\NovaPlayer"; ValueType: string; ValueName: ""; ValueData: "Play with Nova Player"; Tasks: contextmenu; Flags: uninsdeletekey
Root: HKA; Subkey: "Software\Classes\SystemFileAssociations\.mpg\shell\NovaPlayer\command"; ValueType: string; ValueName: ""; ValueData: """{app}\nova-player.exe"" ""%1"""; Tasks: contextmenu
Root: HKA; Subkey: "Software\Classes\SystemFileAssociations\.mpeg\shell\NovaPlayer"; ValueType: string; ValueName: ""; ValueData: "Play with Nova Player"; Tasks: contextmenu; Flags: uninsdeletekey
Root: HKA; Subkey: "Software\Classes\SystemFileAssociations\.mpeg\shell\NovaPlayer\command"; ValueType: string; ValueName: ""; ValueData: """{app}\nova-player.exe"" ""%1"""; Tasks: contextmenu
Root: HKA; Subkey: "Software\Classes\SystemFileAssociations\.ts\shell\NovaPlayer"; ValueType: string; ValueName: ""; ValueData: "Play with Nova Player"; Tasks: contextmenu; Flags: uninsdeletekey
Root: HKA; Subkey: "Software\Classes\SystemFileAssociations\.ts\shell\NovaPlayer\command"; ValueType: string; ValueName: ""; ValueData: """{app}\nova-player.exe"" ""%1"""; Tasks: contextmenu
Root: HKA; Subkey: "Software\Classes\SystemFileAssociations\.m2ts\shell\NovaPlayer"; ValueType: string; ValueName: ""; ValueData: "Play with Nova Player"; Tasks: contextmenu; Flags: uninsdeletekey
Root: HKA; Subkey: "Software\Classes\SystemFileAssociations\.m2ts\shell\NovaPlayer\command"; ValueType: string; ValueName: ""; ValueData: """{app}\nova-player.exe"" ""%1"""; Tasks: contextmenu
Root: HKA; Subkey: "Software\Classes\SystemFileAssociations\.mts\shell\NovaPlayer"; ValueType: string; ValueName: ""; ValueData: "Play with Nova Player"; Tasks: contextmenu; Flags: uninsdeletekey
Root: HKA; Subkey: "Software\Classes\SystemFileAssociations\.mts\shell\NovaPlayer\command"; ValueType: string; ValueName: ""; ValueData: """{app}\nova-player.exe"" ""%1"""; Tasks: contextmenu
Root: HKA; Subkey: "Software\Classes\SystemFileAssociations\.vob\shell\NovaPlayer"; ValueType: string; ValueName: ""; ValueData: "Play with Nova Player"; Tasks: contextmenu; Flags: uninsdeletekey
Root: HKA; Subkey: "Software\Classes\SystemFileAssociations\.vob\shell\NovaPlayer\command"; ValueType: string; ValueName: ""; ValueData: """{app}\nova-player.exe"" ""%1"""; Tasks: contextmenu
Root: HKA; Subkey: "Software\Classes\SystemFileAssociations\.wmv\shell\NovaPlayer"; ValueType: string; ValueName: ""; ValueData: "Play with Nova Player"; Tasks: contextmenu; Flags: uninsdeletekey
Root: HKA; Subkey: "Software\Classes\SystemFileAssociations\.wmv\shell\NovaPlayer\command"; ValueType: string; ValueName: ""; ValueData: """{app}\nova-player.exe"" ""%1"""; Tasks: contextmenu
Root: HKA; Subkey: "Software\Classes\SystemFileAssociations\.flv\shell\NovaPlayer"; ValueType: string; ValueName: ""; ValueData: "Play with Nova Player"; Tasks: contextmenu; Flags: uninsdeletekey
Root: HKA; Subkey: "Software\Classes\SystemFileAssociations\.flv\shell\NovaPlayer\command"; ValueType: string; ValueName: ""; ValueData: """{app}\nova-player.exe"" ""%1"""; Tasks: contextmenu
Root: HKA; Subkey: "Software\Classes\SystemFileAssociations\.f4v\shell\NovaPlayer"; ValueType: string; ValueName: ""; ValueData: "Play with Nova Player"; Tasks: contextmenu; Flags: uninsdeletekey
Root: HKA; Subkey: "Software\Classes\SystemFileAssociations\.f4v\shell\NovaPlayer\command"; ValueType: string; ValueName: ""; ValueData: """{app}\nova-player.exe"" ""%1"""; Tasks: contextmenu
Root: HKA; Subkey: "Software\Classes\SystemFileAssociations\.3gp\shell\NovaPlayer"; ValueType: string; ValueName: ""; ValueData: "Play with Nova Player"; Tasks: contextmenu; Flags: uninsdeletekey
Root: HKA; Subkey: "Software\Classes\SystemFileAssociations\.3gp\shell\NovaPlayer\command"; ValueType: string; ValueName: ""; ValueData: """{app}\nova-player.exe"" ""%1"""; Tasks: contextmenu
Root: HKA; Subkey: "Software\Classes\SystemFileAssociations\.ogv\shell\NovaPlayer"; ValueType: string; ValueName: ""; ValueData: "Play with Nova Player"; Tasks: contextmenu; Flags: uninsdeletekey
Root: HKA; Subkey: "Software\Classes\SystemFileAssociations\.ogv\shell\NovaPlayer\command"; ValueType: string; ValueName: ""; ValueData: """{app}\nova-player.exe"" ""%1"""; Tasks: contextmenu
Root: HKA; Subkey: "Software\Classes\SystemFileAssociations\.rm\shell\NovaPlayer"; ValueType: string; ValueName: ""; ValueData: "Play with Nova Player"; Tasks: contextmenu; Flags: uninsdeletekey
Root: HKA; Subkey: "Software\Classes\SystemFileAssociations\.rm\shell\NovaPlayer\command"; ValueType: string; ValueName: ""; ValueData: """{app}\nova-player.exe"" ""%1"""; Tasks: contextmenu
Root: HKA; Subkey: "Software\Classes\SystemFileAssociations\.rmvb\shell\NovaPlayer"; ValueType: string; ValueName: ""; ValueData: "Play with Nova Player"; Tasks: contextmenu; Flags: uninsdeletekey
Root: HKA; Subkey: "Software\Classes\SystemFileAssociations\.rmvb\shell\NovaPlayer\command"; ValueType: string; ValueName: ""; ValueData: """{app}\nova-player.exe"" ""%1"""; Tasks: contextmenu
Root: HKA; Subkey: "Software\Classes\SystemFileAssociations\.asf\shell\NovaPlayer"; ValueType: string; ValueName: ""; ValueData: "Play with Nova Player"; Tasks: contextmenu; Flags: uninsdeletekey
Root: HKA; Subkey: "Software\Classes\SystemFileAssociations\.asf\shell\NovaPlayer\command"; ValueType: string; ValueName: ""; ValueData: """{app}\nova-player.exe"" ""%1"""; Tasks: contextmenu
Root: HKA; Subkey: "Software\Classes\SystemFileAssociations\.divx\shell\NovaPlayer"; ValueType: string; ValueName: ""; ValueData: "Play with Nova Player"; Tasks: contextmenu; Flags: uninsdeletekey
Root: HKA; Subkey: "Software\Classes\SystemFileAssociations\.divx\shell\NovaPlayer\command"; ValueType: string; ValueName: ""; ValueData: """{app}\nova-player.exe"" ""%1"""; Tasks: contextmenu
Root: HKA; Subkey: "Software\Classes\SystemFileAssociations\.mxf\shell\NovaPlayer"; ValueType: string; ValueName: ""; ValueData: "Play with Nova Player"; Tasks: contextmenu; Flags: uninsdeletekey
Root: HKA; Subkey: "Software\Classes\SystemFileAssociations\.mxf\shell\NovaPlayer\command"; ValueType: string; ValueName: ""; ValueData: """{app}\nova-player.exe"" ""%1"""; Tasks: contextmenu
Root: HKA; Subkey: "Software\Classes\SystemFileAssociations\.nut\shell\NovaPlayer"; ValueType: string; ValueName: ""; ValueData: "Play with Nova Player"; Tasks: contextmenu; Flags: uninsdeletekey
Root: HKA; Subkey: "Software\Classes\SystemFileAssociations\.nut\shell\NovaPlayer\command"; ValueType: string; ValueName: ""; ValueData: """{app}\nova-player.exe"" ""%1"""; Tasks: contextmenu
Root: HKA; Subkey: "Software\Classes\SystemFileAssociations\.gif\shell\NovaPlayer"; ValueType: string; ValueName: ""; ValueData: "Play with Nova Player"; Tasks: contextmenu; Flags: uninsdeletekey
Root: HKA; Subkey: "Software\Classes\SystemFileAssociations\.gif\shell\NovaPlayer\command"; ValueType: string; ValueName: ""; ValueData: """{app}\nova-player.exe"" ""%1"""; Tasks: contextmenu
Root: HKA; Subkey: "Software\Classes\SystemFileAssociations\.mp3\shell\NovaPlayer"; ValueType: string; ValueName: ""; ValueData: "Play with Nova Player"; Tasks: contextmenu; Flags: uninsdeletekey
Root: HKA; Subkey: "Software\Classes\SystemFileAssociations\.mp3\shell\NovaPlayer\command"; ValueType: string; ValueName: ""; ValueData: """{app}\nova-player.exe"" ""%1"""; Tasks: contextmenu
Root: HKA; Subkey: "Software\Classes\SystemFileAssociations\.flac\shell\NovaPlayer"; ValueType: string; ValueName: ""; ValueData: "Play with Nova Player"; Tasks: contextmenu; Flags: uninsdeletekey
Root: HKA; Subkey: "Software\Classes\SystemFileAssociations\.flac\shell\NovaPlayer\command"; ValueType: string; ValueName: ""; ValueData: """{app}\nova-player.exe"" ""%1"""; Tasks: contextmenu
Root: HKA; Subkey: "Software\Classes\SystemFileAssociations\.ogg\shell\NovaPlayer"; ValueType: string; ValueName: ""; ValueData: "Play with Nova Player"; Tasks: contextmenu; Flags: uninsdeletekey
Root: HKA; Subkey: "Software\Classes\SystemFileAssociations\.ogg\shell\NovaPlayer\command"; ValueType: string; ValueName: ""; ValueData: """{app}\nova-player.exe"" ""%1"""; Tasks: contextmenu
Root: HKA; Subkey: "Software\Classes\SystemFileAssociations\.oga\shell\NovaPlayer"; ValueType: string; ValueName: ""; ValueData: "Play with Nova Player"; Tasks: contextmenu; Flags: uninsdeletekey
Root: HKA; Subkey: "Software\Classes\SystemFileAssociations\.oga\shell\NovaPlayer\command"; ValueType: string; ValueName: ""; ValueData: """{app}\nova-player.exe"" ""%1"""; Tasks: contextmenu
Root: HKA; Subkey: "Software\Classes\SystemFileAssociations\.opus\shell\NovaPlayer"; ValueType: string; ValueName: ""; ValueData: "Play with Nova Player"; Tasks: contextmenu; Flags: uninsdeletekey
Root: HKA; Subkey: "Software\Classes\SystemFileAssociations\.opus\shell\NovaPlayer\command"; ValueType: string; ValueName: ""; ValueData: """{app}\nova-player.exe"" ""%1"""; Tasks: contextmenu
Root: HKA; Subkey: "Software\Classes\SystemFileAssociations\.wav\shell\NovaPlayer"; ValueType: string; ValueName: ""; ValueData: "Play with Nova Player"; Tasks: contextmenu; Flags: uninsdeletekey
Root: HKA; Subkey: "Software\Classes\SystemFileAssociations\.wav\shell\NovaPlayer\command"; ValueType: string; ValueName: ""; ValueData: """{app}\nova-player.exe"" ""%1"""; Tasks: contextmenu
Root: HKA; Subkey: "Software\Classes\SystemFileAssociations\.wma\shell\NovaPlayer"; ValueType: string; ValueName: ""; ValueData: "Play with Nova Player"; Tasks: contextmenu; Flags: uninsdeletekey
Root: HKA; Subkey: "Software\Classes\SystemFileAssociations\.wma\shell\NovaPlayer\command"; ValueType: string; ValueName: ""; ValueData: """{app}\nova-player.exe"" ""%1"""; Tasks: contextmenu
Root: HKA; Subkey: "Software\Classes\SystemFileAssociations\.m4a\shell\NovaPlayer"; ValueType: string; ValueName: ""; ValueData: "Play with Nova Player"; Tasks: contextmenu; Flags: uninsdeletekey
Root: HKA; Subkey: "Software\Classes\SystemFileAssociations\.m4a\shell\NovaPlayer\command"; ValueType: string; ValueName: ""; ValueData: """{app}\nova-player.exe"" ""%1"""; Tasks: contextmenu
Root: HKA; Subkey: "Software\Classes\SystemFileAssociations\.aac\shell\NovaPlayer"; ValueType: string; ValueName: ""; ValueData: "Play with Nova Player"; Tasks: contextmenu; Flags: uninsdeletekey
Root: HKA; Subkey: "Software\Classes\SystemFileAssociations\.aac\shell\NovaPlayer\command"; ValueType: string; ValueName: ""; ValueData: """{app}\nova-player.exe"" ""%1"""; Tasks: contextmenu
Root: HKA; Subkey: "Software\Classes\SystemFileAssociations\.aiff\shell\NovaPlayer"; ValueType: string; ValueName: ""; ValueData: "Play with Nova Player"; Tasks: contextmenu; Flags: uninsdeletekey
Root: HKA; Subkey: "Software\Classes\SystemFileAssociations\.aiff\shell\NovaPlayer\command"; ValueType: string; ValueName: ""; ValueData: """{app}\nova-player.exe"" ""%1"""; Tasks: contextmenu
Root: HKA; Subkey: "Software\Classes\SystemFileAssociations\.aif\shell\NovaPlayer"; ValueType: string; ValueName: ""; ValueData: "Play with Nova Player"; Tasks: contextmenu; Flags: uninsdeletekey
Root: HKA; Subkey: "Software\Classes\SystemFileAssociations\.aif\shell\NovaPlayer\command"; ValueType: string; ValueName: ""; ValueData: """{app}\nova-player.exe"" ""%1"""; Tasks: contextmenu
Root: HKA; Subkey: "Software\Classes\SystemFileAssociations\.ape\shell\NovaPlayer"; ValueType: string; ValueName: ""; ValueData: "Play with Nova Player"; Tasks: contextmenu; Flags: uninsdeletekey
Root: HKA; Subkey: "Software\Classes\SystemFileAssociations\.ape\shell\NovaPlayer\command"; ValueType: string; ValueName: ""; ValueData: """{app}\nova-player.exe"" ""%1"""; Tasks: contextmenu
Root: HKA; Subkey: "Software\Classes\SystemFileAssociations\.wv\shell\NovaPlayer"; ValueType: string; ValueName: ""; ValueData: "Play with Nova Player"; Tasks: contextmenu; Flags: uninsdeletekey
Root: HKA; Subkey: "Software\Classes\SystemFileAssociations\.wv\shell\NovaPlayer\command"; ValueType: string; ValueName: ""; ValueData: """{app}\nova-player.exe"" ""%1"""; Tasks: contextmenu
Root: HKA; Subkey: "Software\Classes\SystemFileAssociations\.tta\shell\NovaPlayer"; ValueType: string; ValueName: ""; ValueData: "Play with Nova Player"; Tasks: contextmenu; Flags: uninsdeletekey
Root: HKA; Subkey: "Software\Classes\SystemFileAssociations\.tta\shell\NovaPlayer\command"; ValueType: string; ValueName: ""; ValueData: """{app}\nova-player.exe"" ""%1"""; Tasks: contextmenu
Root: HKA; Subkey: "Software\Classes\SystemFileAssociations\.ac3\shell\NovaPlayer"; ValueType: string; ValueName: ""; ValueData: "Play with Nova Player"; Tasks: contextmenu; Flags: uninsdeletekey
Root: HKA; Subkey: "Software\Classes\SystemFileAssociations\.ac3\shell\NovaPlayer\command"; ValueType: string; ValueName: ""; ValueData: """{app}\nova-player.exe"" ""%1"""; Tasks: contextmenu
Root: HKA; Subkey: "Software\Classes\SystemFileAssociations\.dts\shell\NovaPlayer"; ValueType: string; ValueName: ""; ValueData: "Play with Nova Player"; Tasks: contextmenu; Flags: uninsdeletekey
Root: HKA; Subkey: "Software\Classes\SystemFileAssociations\.dts\shell\NovaPlayer\command"; ValueType: string; ValueName: ""; ValueData: """{app}\nova-player.exe"" ""%1"""; Tasks: contextmenu
Root: HKA; Subkey: "Software\Classes\SystemFileAssociations\.mka\shell\NovaPlayer"; ValueType: string; ValueName: ""; ValueData: "Play with Nova Player"; Tasks: contextmenu; Flags: uninsdeletekey
Root: HKA; Subkey: "Software\Classes\SystemFileAssociations\.mka\shell\NovaPlayer\command"; ValueType: string; ValueName: ""; ValueData: """{app}\nova-player.exe"" ""%1"""; Tasks: contextmenu
Root: HKA; Subkey: "Software\Classes\SystemFileAssociations\.au\shell\NovaPlayer"; ValueType: string; ValueName: ""; ValueData: "Play with Nova Player"; Tasks: contextmenu; Flags: uninsdeletekey
Root: HKA; Subkey: "Software\Classes\SystemFileAssociations\.au\shell\NovaPlayer\command"; ValueType: string; ValueName: ""; ValueData: """{app}\nova-player.exe"" ""%1"""; Tasks: contextmenu
Root: HKA; Subkey: "Software\Classes\SystemFileAssociations\.amr\shell\NovaPlayer"; ValueType: string; ValueName: ""; ValueData: "Play with Nova Player"; Tasks: contextmenu; Flags: uninsdeletekey
Root: HKA; Subkey: "Software\Classes\SystemFileAssociations\.amr\shell\NovaPlayer\command"; ValueType: string; ValueName: ""; ValueData: """{app}\nova-player.exe"" ""%1"""; Tasks: contextmenu

[Code]
function ToolAvailable(const FileName, OverrideVar: String): Boolean;
var
  OverridePath: String;
begin
  Result := FileExists(ExpandConstant('{app}\') + FileName) or
    (FileSearch(FileName, GetEnv('PATH')) <> '');
  if (not Result) and (OverrideVar <> '') then begin
    OverridePath := RemoveQuotes(GetEnv(OverrideVar));
    Result := (OverridePath <> '') and FileExists(OverridePath);
  end;
end;

procedure CurStepChanged(CurStep: TSetupStep);
var
  Notes: String;
begin
  if CurStep <> ssPostInstall then
    Exit;

  Notes := 'Nova Player has been installed.' + #13#10#13#10;
  if (not ToolAvailable('ffmpeg.exe', '')) or (not ToolAvailable('ffprobe.exe', '')) then
    Notes := Notes + 'The native backend needs FFmpeg and ffprobe. Install them separately: winget install --id Gyan.FFmpeg' + #13#10;
  if not ToolAvailable('mpv.exe', 'NOVA_MPV') then
    Notes := Notes + 'The optional mpv backend was not found by Setup. Install shinchiro.mpv or set NOVA_MPV / Settings > Backend.' + #13#10;
  if not ToolAvailable('yt-dlp.exe', 'NOVA_YTDLP') then
    Notes := Notes + 'Optional URL playback needs yt-dlp. Install it separately or set NOVA_YTDLP / Settings > Backend.' + #13#10;
  if not ToolAvailable('rqbit.exe', 'NOVA_RQBIT') then
    Notes := Notes + 'Torrent magnet streaming needs rqbit. Install it separately or set NOVA_RQBIT.' + #13#10;
  if WizardIsTaskSelected('bundledtools') then
    Notes := Notes + 'Bundled tools: FFmpeg {#FFmpegVersion} (GPL), mpv {#MpvVersion} (GPL), yt-dlp {#YtdlpVersion} (Unlicense), rqbit {#RqbitVersion} (Apache-2.0). Licenses and source offers are in ' + ExpandConstant('{app}\licenses') + '.' + #13#10;
  if WizardIsTaskSelected('associate') then
    Notes := Notes + 'Windows 10/11 may ask you to confirm Nova Player in Settings > Apps > Default apps. Existing defaults were not changed.' + #13#10;
  if WizardIsTaskSelected('startup') then
    Notes := Notes + 'Nova Player will run at sign-in. You can remove it in Settings > Apps > Startup.' + #13#10;
  Notes := Notes + #13#10 + 'See README.md for dependencies and SmartScreen notes.';

  WizardForm.FinishedLabel.Caption := Notes;
  WizardForm.AdjustLabelHeight(WizardForm.FinishedLabel);
end;
