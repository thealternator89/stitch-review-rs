; Stitch Review Windows Installer Script (NSIS)
; One-click per-user installation matching Squirrel / modern Electron behavior.

!include "MUI2.nsh"
!include "FileFunc.nsh"

; --------------------------------------------------
; General Definitions
; --------------------------------------------------
!define PRODUCT_NAME "Stitch Review"
!define PRODUCT_PUBLISHER "Stitch"
!define APP_DIR_NAME "StitchReview"
!define EXECUTABLE_NAME "stitch-review-rs.exe"
!define APP_USER_MODEL_ID "nz.thealternator.StitchReview"

!ifndef VERSION
  !define VERSION "0.1.0"
!endif

!ifndef VI_VERSION
  !define VI_VERSION "${VERSION}.0"
!endif

!ifndef ICON_PATH
  !define ICON_PATH "assets\icon.ico"
!endif

!ifndef PNG_ICON_PATH
  !define PNG_ICON_PATH "assets\icon.png"
!endif

!ifndef EXE_PATH
  !define EXE_PATH "target\x86_64-pc-windows-msvc\release\stitch-review-rs.exe"
!endif

!ifndef RUNTIME_DIR
  !define RUNTIME_DIR "target\copilot-runtime"
!endif

!ifndef OUTPUT_FILE
  !define OUTPUT_FILE "target\x86_64-pc-windows-msvc\release\Stitch-Review-Setup.exe"
!endif

; --------------------------------------------------
; Installer Settings
; --------------------------------------------------
Name "${PRODUCT_NAME}"
OutFile "${OUTPUT_FILE}"
InstallDir "$LOCALAPPDATA\Programs\${APP_DIR_NAME}"
InstallDirRegKey HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\${APP_DIR_NAME}" "InstallLocation"
RequestExecutionLevel user
SetCompressor /SOLID lzma

; Icons
!define MUI_ICON "${ICON_PATH}"
!define MUI_UNICON "${ICON_PATH}"

; Version Information
VIProductVersion "${VI_VERSION}"
VIAddVersionKey "ProductName" "${PRODUCT_NAME}"
VIAddVersionKey "CompanyName" "${PRODUCT_PUBLISHER}"
VIAddVersionKey "LegalCopyright" "${PRODUCT_PUBLISHER}"
VIAddVersionKey "FileDescription" "${PRODUCT_NAME} Setup"
VIAddVersionKey "FileVersion" "${VI_VERSION}"
VIAddVersionKey "ProductVersion" "${VERSION}"

; --------------------------------------------------
; Modern UI Settings (One-Click / Minimal UI)
; --------------------------------------------------
!define MUI_ABORTWARNING
AutoCloseWindow true
ShowInstDetails nevershow

!insertmacro MUI_PAGE_INSTFILES
!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES
!insertmacro MUI_LANGUAGE "English"

; --------------------------------------------------
; Installer Section
; --------------------------------------------------
Section "MainSection" SEC01
  ; Terminate running instance and any child Copilot runtime processes before replacing files
  nsExec::Exec 'taskkill /F /T /IM ${EXECUTABLE_NAME}'

  ; Wait briefly for Windows file handles to release before overwriting the binary
  StrCpy $R0 0
  wait_exe_unlock:
    IfFileExists "$INSTDIR\${EXECUTABLE_NAME}" 0 exe_unlocked
    ClearErrors
    Delete "$INSTDIR\${EXECUTABLE_NAME}"
    IfErrors 0 exe_unlocked
    IntOp $R0 $R0 + 1
    IntCmp $R0 10 exe_unlocked 0 exe_unlocked
    Sleep 300
    Goto wait_exe_unlock
  exe_unlocked:

  ; If a bundled copilot-runtime.exe inside $INSTDIR is still locked, terminate only matching processes from $INSTDIR
  IfFileExists "$INSTDIR\copilot-runtime\copilot-runtime.exe" 0 runtime_unlocked
  ClearErrors
  Delete "$INSTDIR\copilot-runtime\copilot-runtime.exe"
  IfErrors 0 runtime_unlocked
  nsExec::Exec 'powershell -NoProfile -NonInteractive -Command "$$target = [System.IO.Path]::GetFullPath(''$INSTDIR\copilot-runtime\copilot-runtime.exe''); Get-Process -Name copilot-runtime -ErrorAction SilentlyContinue | Where-Object { $$_.Path -and [System.IO.Path]::GetFullPath($$_.Path) -ieq $$target } | Stop-Process -Force -ErrorAction SilentlyContinue"'
  StrCpy $R0 0
  wait_runtime_unlock:
    IfFileExists "$INSTDIR\copilot-runtime\copilot-runtime.exe" 0 runtime_unlocked
    ClearErrors
    Delete "$INSTDIR\copilot-runtime\copilot-runtime.exe"
    IfErrors 0 runtime_unlocked
    IntOp $R0 $R0 + 1
    IntCmp $R0 10 runtime_unlocked 0 runtime_unlocked
    Sleep 300
    Goto wait_runtime_unlock
  runtime_unlocked:

  ; Set output destination and copy executable and icon
  SetOutPath "$INSTDIR"
  File "/oname=${EXECUTABLE_NAME}" "${EXE_PATH}"
  File "/oname=icon.ico" "${ICON_PATH}"
  File "/oname=icon.png" "${PNG_ICON_PATH}"

  ; Replace bundled Copilot runtime cleanly on upgrades
  RMDir /r "$INSTDIR\copilot-runtime"
  SetOutPath "$INSTDIR\copilot-runtime"
  File /r /x "*.staging-*" /x ".hostless-runtime-assets-v1" "${RUNTIME_DIR}\*"
  SetOutPath "$INSTDIR"

  ; Write uninstaller
  WriteUninstaller "$INSTDIR\uninstall.exe"

  ; Create Start Menu shortcut (No desktop shortcut as configured)
  CreateDirectory "$SMPROGRAMS\${PRODUCT_NAME}"
  CreateShortcut "$SMPROGRAMS\${PRODUCT_NAME}\${PRODUCT_NAME}.lnk" "$INSTDIR\${EXECUTABLE_NAME}" "" "$INSTDIR\icon.ico" 0

  ; Register AppUserModelId for branded Windows Toast notifications
  WriteRegStr HKCU "Software\Classes\AppUserModelId\${APP_USER_MODEL_ID}" "DisplayName" "${PRODUCT_NAME}"
  WriteRegStr HKCU "Software\Classes\AppUserModelId\${APP_USER_MODEL_ID}" "IconUri" "$INSTDIR\icon.png"

  ; Register in Windows Add/Remove Programs (HKCU per-user)
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\${APP_DIR_NAME}" "DisplayName" "${PRODUCT_NAME}"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\${APP_DIR_NAME}" "DisplayIcon" "$INSTDIR\icon.ico,0"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\${APP_DIR_NAME}" "DisplayVersion" "${VERSION}"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\${APP_DIR_NAME}" "Publisher" "${PRODUCT_PUBLISHER}"
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\${APP_DIR_NAME}" "UninstallString" '"$INSTDIR\uninstall.exe"'
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\${APP_DIR_NAME}" "QuietUninstallString" '"$INSTDIR\uninstall.exe" /S'
  WriteRegStr HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\${APP_DIR_NAME}" "InstallLocation" "$INSTDIR"
  WriteRegDWORD HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\${APP_DIR_NAME}" "NoModify" 1
  WriteRegDWORD HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\${APP_DIR_NAME}" "NoRepair" 1

  ; Immediately launch the installed application
  Exec '"$INSTDIR\${EXECUTABLE_NAME}"'
SectionEnd

; --------------------------------------------------
; Uninstaller Section
; --------------------------------------------------
Section "Uninstall"
  ; Terminate running instance and any child Copilot runtime processes before deleting files
  nsExec::Exec 'taskkill /F /T /IM ${EXECUTABLE_NAME}'

  ; Remove Start Menu shortcut and folder
  Delete "$SMPROGRAMS\${PRODUCT_NAME}\${PRODUCT_NAME}.lnk"
  RMDir "$SMPROGRAMS\${PRODUCT_NAME}"

  ; Remove application files
  Delete "$INSTDIR\${EXECUTABLE_NAME}"
  Delete "$INSTDIR\icon.ico"
  Delete "$INSTDIR\icon.png"
  Delete "$INSTDIR\uninstall.exe"
  RMDir /r "$INSTDIR\copilot-runtime"
  RMDir "$INSTDIR"

  ; Remove AppUserModelId and notification settings registry keys
  DeleteRegKey HKCU "Software\Classes\AppUserModelId\${APP_USER_MODEL_ID}"
  DeleteRegKey HKCU "Software\Microsoft\Windows\CurrentVersion\Notifications\Settings\${APP_USER_MODEL_ID}"

  ; Remove Add/Remove Programs registry key
  DeleteRegKey HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\${APP_DIR_NAME}"
SectionEnd
