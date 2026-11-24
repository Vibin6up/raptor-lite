; Raptor Lite — Windows installer (P6-B1b; PLAN §11 P6-B1).
;
; Built by `cargo xtask dist windows` from WSL via makensis:
;
;   makensis -NOCD -DVERSION=<v> -DSTAGE=<abs stage dir> -DOUTFILE=<abs out> installer.nsi
;
; Per-user install by default: files go under %LOCALAPPDATA%\Programs\Raptor
; Lite, the Start-menu shortcut and the uninstaller register under HKCU, and
; `RequestExecutionLevel user` keeps the whole thing free of admin rights.
; The stage dir carries rl-gui.exe, rl-cli.exe, the mingw runtime DLLs,
; LICENSE and the LICENSES/ folder with THIRD_PARTY_LICENSES.html (P6-B2c).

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
;   -DVERSION=<version>   workspace version
;   -DPUBLISHER=<name>    the one publisher (P6-G19)
;   -DSTAGE=<abs dir>     stage dir with exes, DLLs, licenses, icon
;   -DOUTFILE=<abs path>  where to write the installer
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

!include "MUI2.nsh"

!define MUI_ICON "${STAGE}\raptor-lite.ico"
!define MUI_UNICON "${STAGE}\raptor-lite.ico"

InstallDir "$LOCALAPPDATA\Programs\Raptor Lite"
InstallDirRegKey HKCU "${PRODUCT_DIR_REGKEY}" "${PRODUCT_DIR_REGVAL}"

; No UAC prompt: the install touches only the current user's hive and folders.
RequestExecutionLevel user

; --- installer pages
!insertmacro MUI_PAGE_WELCOME
!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_INSTFILES
!define MUI_FINISHPAGE_RUN "$INSTDIR\rl-gui.exe"
!define MUI_FINISHPAGE_RUN_TEXT "Launch Raptor Lite"
!insertmacro MUI_PAGE_FINISH

; --- uninstaller pages
!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES
!insertmacro MUI_UNPAGE_FINISH

!insertmacro MUI_LANGUAGE "English"

Section "Install"
  SetShellVarContext current
  SetOutPath "$INSTDIR"
  File "${STAGE}\rl-gui.exe"
  File "${STAGE}\rl-cli.exe"
  ; mingw runtime DLLs (libgcc_s_seh-1, libwinpthread-1, libstdc++-6, ...) —
  ; /nonfatal: the glob may match nothing when the CRT is linked statically.
  File /nonfatal "${STAGE}\*.dll"
  File "${STAGE}\LICENSE"
  ; The feather icon (P6-BRAND) for the Start-menu shortcuts: rl-gui.exe embeds it
  ; too (build.rs, PLAN §9.6 exception), but rl-cli.exe has none of its own.
  File "${STAGE}\raptor-lite.ico"
  ; Third-party notices for every dependency we bundle — required in each
  ; binary we hand out, the installer included (P6-B2c-F1). No /nonfatal:
  ; a missing file must fail the build, not warn (makensis 7010) and hide.
  SetOutPath "$INSTDIR\LICENSES"
  File "${STAGE}\LICENSES\THIRD_PARTY_LICENSES.html"
  SetOutPath "$INSTDIR"

  WriteUninstaller "$INSTDIR\Uninstall Raptor Lite.exe"
  WriteRegStr HKCU "${PRODUCT_DIR_REGKEY}" "${PRODUCT_DIR_REGVAL}" "$INSTDIR"

  CreateDirectory "$SMPROGRAMS\Raptor Lite"
  CreateShortcut "$SMPROGRAMS\Raptor Lite\Raptor Lite.lnk" "$INSTDIR\rl-gui.exe" "" "$INSTDIR\raptor-lite.ico" 0
  CreateShortcut "$SMPROGRAMS\Raptor Lite\Raptor Lite Command Line.lnk" "$INSTDIR\rl-cli.exe" "" "$INSTDIR\raptor-lite.ico" 0
  CreateShortcut "$SMPROGRAMS\Raptor Lite\Uninstall Raptor Lite.lnk" "$INSTDIR\Uninstall Raptor Lite.exe"
SectionEnd

Section "Uninstall"
  SetShellVarContext current
  Delete "$INSTDIR\rl-gui.exe"
  Delete "$INSTDIR\rl-cli.exe"
  Delete "$INSTDIR\*.dll"
  Delete "$INSTDIR\LICENSE"
  Delete "$INSTDIR\raptor-lite.ico"
  Delete "$INSTDIR\LICENSES\THIRD_PARTY_LICENSES.html"
  RMDir "$INSTDIR\LICENSES"
  Delete "$INSTDIR\Uninstall Raptor Lite.exe"
  RMDir "$INSTDIR"
  Delete "$SMPROGRAMS\Raptor Lite\Raptor Lite.lnk"
  Delete "$SMPROGRAMS\Raptor Lite\Raptor Lite Command Line.lnk"
  Delete "$SMPROGRAMS\Raptor Lite\Uninstall Raptor Lite.lnk"
  RMDir "$SMPROGRAMS\Raptor Lite"
  DeleteRegKey HKCU "${PRODUCT_DIR_REGKEY}"
SectionEnd
