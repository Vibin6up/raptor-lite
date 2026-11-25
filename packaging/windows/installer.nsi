; Raptor Lite — Windows installer (P6-B1b; PLAN §11 P6-B1; P6-G14).
;
; Built by `cargo xtask dist windows` from WSL via makensis:
;
;   makensis -NOCD -DVERSION=<v> -DPUBLISHER=<p> -DSTAGE=<abs stage dir>
;            -DOUTFILE=<abs out> -DFILELIST=<abs installer-files.nsh>
;            -DVERSION_QUAD=<a.b.c.0> -DSIZE_KB=<KiB> installer.nsi
;
; Per-user install by default: files go under %LOCALAPPDATA%\Programs\Raptor
; Lite, the Start-menu shortcut and the uninstaller register under HKCU, and
; `RequestExecutionLevel user` keeps the whole thing free of admin rights.
; The stage dir carries rl-gui.exe, rl-cli.exe, the mingw runtime DLLs,
; LICENSE and the LICENSES/ folder with THIRD_PARTY_LICENSES.html (P6-B2c).
;
; P6-G14 (finding 050): install copies and uninstall removes exactly the
; staged files (the generated ${FILELIST}, never a `*.dll` glob in a
; user-chosen folder); the app registers in the HKCU Uninstall key
; (Settings → Apps); the installer carries a version resource; a running
; rl-gui.exe is caught before install and uninstall; an upgrade first runs
; the old uninstaller silently; and the wallet data (%APPDATA%\RaptorLite)
; is never touched — the uninstaller finish page says so.

Unicode true
Name "Raptor Lite"
OutFile "${OUTFILE}"
; Solid LZMA: the two ~30 MiB exes compress far better than zlib (42% → ~8%).
SetCompressor /SOLID lzma

!define PRODUCT_NAME "Raptor Lite"
!define PRODUCT_VERSION "${VERSION}"
!define PRODUCT_PUBLISHER "${PUBLISHER}"
!define PRODUCT_DIR_REGKEY "Software\Raptor Lite"
!define PRODUCT_DIR_REGVAL "InstallDir"

; makensis defines (passed by `cargo xtask dist windows`):
;   -DVERSION=<version>      workspace version
;   -DPUBLISHER=<name>       the one publisher (P6-G19)
;   -DSTAGE=<abs dir>        stage dir with exes, DLLs, licenses, icon
;   -DOUTFILE=<abs path>     where to write the installer
;   -DFILELIST=<abs path>    generated file list (installer-files.nsh, P6-G14)
;   -DVERSION_QUAD=<a.b.c.0> numeric core of VERSION (P6-G14)
;   -DSIZE_KB=<KiB>          staged size in KiB (P6-G14)
!ifndef VERSION
  !error "VERSION must be passed as -DVERSION=<version>"
!endif
!ifndef PUBLISHER
  !error "PUBLISHER must be passed as -DPUBLISHER=<publisher>"
!endif
!ifndef STAGE
  !error "STAGE must be passed as -DSTAGE=<dir>"
!endif
!ifndef OUTFILE
  !error "OUTFILE must be passed as -DOUTFILE=<path>"
!endif
!ifndef FILELIST
  !error "FILELIST must be passed as -DFILELIST=<path>"
!endif
!ifndef VERSION_QUAD
  !error "VERSION_QUAD must be passed as -DVERSION_QUAD=<a.b.c.0>"
!endif
!ifndef SIZE_KB
  !error "SIZE_KB must be passed as -DSIZE_KB=<KiB>"
!endif

!include "MUI2.nsh"

; Version information of the installer itself (finding 050: none before
; P6-G14). VIProductVersion needs exactly four dotted numbers, hence
; ${VERSION_QUAD}; FileVersion/ProductVersion carry the full version.
VIProductVersion "${VERSION_QUAD}"
VIAddVersionKey /LANG=1033 "ProductName" "Raptor Lite"
VIAddVersionKey /LANG=1033 "CompanyName" "${PRODUCT_PUBLISHER}"
VIAddVersionKey /LANG=1033 "FileDescription" "Raptor Lite installer"
VIAddVersionKey /LANG=1033 "FileVersion" "${VERSION}"
VIAddVersionKey /LANG=1033 "ProductVersion" "${VERSION}"
VIAddVersionKey /LANG=1033 "LegalCopyright" "Copyright (C) ${PRODUCT_PUBLISHER}"

!define MUI_ICON "${STAGE}\raptor-lite.ico"
!define MUI_UNICON "${STAGE}\raptor-lite.ico"

; The generated file list (P6-G14): RL_INSTALL_FILES / RL_UNINSTALL_FILES
; over exactly the staged files, sorted, no wildcards.
!include "${FILELIST}"

InstallDir "$LOCALAPPDATA\Programs\Raptor Lite"
InstallDirRegKey HKCU "${PRODUCT_DIR_REGKEY}" "${PRODUCT_DIR_REGVAL}"

; No UAC prompt: the install touches only the current user's hive and folders.
RequestExecutionLevel user

; A running rl-gui.exe cannot be opened for writing: opening its file is a
; cheap running probe (finding 050). Retry rechecks until the app is closed;
; Cancel aborts the whole install/uninstall. A silent run (/S) answers
; Cancel (/SD IDCANCEL; without /SD NSIS still shows the box and waits),
; so it aborts with error level 2. NSIS requires the `un.` prefix
; for functions the uninstaller section calls, so the pair below shares one
; body.
Function RL_CHECK_RUNNING
RL_LOOP:
  ClearErrors
  FileOpen $0 "$INSTDIR\rl-gui.exe" a
  IfErrors RL_PROMPT 0
  FileClose $0
  Return
RL_PROMPT:
  MessageBox MB_RETRYCANCEL "Raptor Lite is running. Close it, then press Retry." /SD IDCANCEL IDRETRY RL_LOOP IDCANCEL RL_ABORT
RL_ABORT:
  Abort
FunctionEnd

Function un.RL_CHECK_RUNNING
RL_LOOP:
  ClearErrors
  FileOpen $0 "$INSTDIR\rl-gui.exe" a
  IfErrors RL_PROMPT 0
  FileClose $0
  Return
RL_PROMPT:
  MessageBox MB_RETRYCANCEL "Raptor Lite is running. Close it, then press Retry." /SD IDCANCEL IDRETRY RL_LOOP IDCANCEL RL_ABORT
RL_ABORT:
  Abort
FunctionEnd

; Directory-page leave hook (MUI_PAGE_CUSTOMFUNCTION_LEAVE): append
; \Raptor Lite unless the chosen folder is already a "Raptor Lite" folder
; (its last path component), so an install never shares a foreign folder
; (finding 050). This NSIS build (Debian) ships no StringLen/StringLoad —
; the length comes from kernel32 via System::Call (into $R0: .R0, as .r0 is $0), the tail from StrCpy's
; len/start parameters.
Function RL_DIR_LEAVE
  System::Call 'kernel32::lstrlenW(w "$INSTDIR") i .R0'
  IntCmpU $R0 11 RL_SUFFIX RL_APPEND RL_SUFFIX
RL_SUFFIX:
  IntOp $R2 $R0 - 11
  StrCpy $R3 "$INSTDIR" 11 $R2
  StrCmp $R3 "Raptor Lite" RL_TAIL_OK RL_APPEND
RL_TAIL_OK:
  IntCmp $R2 0 RL_KEEP +1 +1
  IntOp $R5 $R2 - 1
  StrCpy $R4 "$INSTDIR" 1 $R5
  StrCmp $R4 "\" RL_KEEP 0
  StrCmp $R4 ":" RL_KEEP RL_APPEND
RL_KEEP:
  Return
RL_APPEND:
  StrCpy $R3 "$INSTDIR"
  StrCpy $INSTDIR "$R3\Raptor Lite"
FunctionEnd

; --- installer pages
!insertmacro MUI_PAGE_WELCOME
!define MUI_PAGE_CUSTOMFUNCTION_LEAVE RL_DIR_LEAVE
!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_INSTFILES
!define MUI_FINISHPAGE_RUN "$INSTDIR\rl-gui.exe"
!define MUI_FINISHPAGE_RUN_TEXT "Launch Raptor Lite"
!insertmacro MUI_PAGE_FINISH

; --- uninstaller pages
!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES
; The wallet data is never removed (finding 050) — say so. The finish pages
; share their MUI_FINISHPAGE_* text symbols (this MUI build has no
; uninstall-only finish-text symbol), but each page declaration UNSETs them
; again, so a define right before the uninstaller finish page reaches only
; that page.
!define MUI_FINISHPAGE_TEXT "Your wallet data in %APPDATA%\RaptorLite was not removed."
!insertmacro MUI_UNPAGE_FINISH

!insertmacro MUI_LANGUAGE "English"

Section "Install"
  SetShellVarContext current
  ; A running app locks its own exe — catch it before touching anything.
  IfFileExists "$INSTDIR\rl-gui.exe" 0 +2
  Call RL_CHECK_RUNNING
  ; Upgrade: remove the previous install with its own exact file list
  ; (silent; the wallet data is untouched).
  IfFileExists "$INSTDIR\Uninstall Raptor Lite.exe" 0 +2
  ExecWait '"$INSTDIR\Uninstall Raptor Lite.exe" /S _?=$INSTDIR'
  ; Exactly the staged files (P6-G14) — no wildcard glob.
  !insertmacro RL_INSTALL_FILES
  WriteUninstaller "$INSTDIR\Uninstall Raptor Lite.exe"
  WriteRegStr HKCU "${PRODUCT_DIR_REGKEY}" "${PRODUCT_DIR_REGVAL}" "$INSTDIR"
  ; Uninstall registration: Settings → Apps lists the wallet (finding 050).
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\Raptor Lite" "DisplayName" "Raptor Lite"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\Raptor Lite" "DisplayVersion" "${VERSION}"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\Raptor Lite" "Publisher" "${PRODUCT_PUBLISHER}"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\Raptor Lite" "UninstallString" '"$INSTDIR\Uninstall Raptor Lite.exe"'
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\Raptor Lite" "DisplayIcon" "$INSTDIR\raptor-lite.ico"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\Raptor Lite" "InstallLocation" "$INSTDIR"
  WriteRegDWord HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\Raptor Lite" "EstimatedSize" ${SIZE_KB}
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\Raptor Lite" "NoModify" "1"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\Raptor Lite" "NoRepair" "1"

  CreateDirectory "$SMPROGRAMS\Raptor Lite"
  CreateShortcut "$SMPROGRAMS\Raptor Lite\Raptor Lite.lnk" "$INSTDIR\rl-gui.exe" "" "$INSTDIR\raptor-lite.ico" 0
  CreateShortcut "$SMPROGRAMS\Raptor Lite\Raptor Lite Command Line.lnk" "$INSTDIR\rl-cli.exe" "" "$INSTDIR\raptor-lite.ico" 0
  CreateShortcut "$SMPROGRAMS\Raptor Lite\Uninstall Raptor Lite.lnk" "$INSTDIR\Uninstall Raptor Lite.exe"
SectionEnd

Section "Uninstall"
  SetShellVarContext current
  ; Same guard as the install: no silent failure on a locked exe.
  IfFileExists "$INSTDIR\rl-gui.exe" 0 +2
  Call un.RL_CHECK_RUNNING
  ; Exactly the staged files (P6-G14) — no wildcard glob.
  !insertmacro RL_UNINSTALL_FILES
  Delete "$INSTDIR\Uninstall Raptor Lite.exe"
  RMDir "$INSTDIR"
  Delete "$SMPROGRAMS\Raptor Lite\Raptor Lite.lnk"
  Delete "$SMPROGRAMS\Raptor Lite\Raptor Lite Command Line.lnk"
  Delete "$SMPROGRAMS\Raptor Lite\Uninstall Raptor Lite.lnk"
  RMDir "$SMPROGRAMS\Raptor Lite"
  DeleteRegKey HKCU "${PRODUCT_DIR_REGKEY}"
  DeleteRegKey HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\Raptor Lite"
SectionEnd
