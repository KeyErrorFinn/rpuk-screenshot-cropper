; Replaces version 2.x, which was made with Electron and has its own installer. Only its program files and shortcuts are
; removed. Its settings and crop history in %APPDATA%\rpuk-screenshot-cropper stay, and the app copies them when it
; first starts. If anything goes wrong here, the old version is left alone and this installation continues.

!include "${__FILEDIR__}\installer-update.nsh"

!define ELECTRON_UNINSTALL_KEY "Software\Microsoft\Windows\CurrentVersion\Uninstall\efe55527-19a6-59d9-9e25-65b33eea7072"
!define ELECTRON_NAME "RPUK Screenshot Cropper"
!define ELECTRON_BINARY "rpuk-screenshot-cropper.exe"
!define ELECTRON_UNINSTALLER "Uninstall rpuk-screenshot-cropper.exe"

!macro NSIS_HOOK_PREINSTALL
  Push $R0
  Push $R1
  Push $R2
  ReadRegStr $R0 HKCU "${ELECTRON_UNINSTALL_KEY}" "DisplayName"
  StrLen $R1 "${ELECTRON_NAME}"
  StrCpy $R0 $R0 $R1
  ${If} $R0 == "${ELECTRON_NAME}"
    ; The value is: "C:\...\Uninstall rpuk-screenshot-cropper.exe" /currentuser
    ReadRegStr $R0 HKCU "${ELECTRON_UNINSTALL_KEY}" "UninstallString"
    StrLen $R1 '\${ELECTRON_UNINSTALLER}" /currentuser'
    StrCpy $R2 $R0 "" -$R1
    ${If} $R2 == '\${ELECTRON_UNINSTALLER}" /currentuser'
      StrCpy $R0 $R0 -$R1 1
      ${If} ${FileExists} "$R0\${ELECTRON_UNINSTALLER}"
        ; Asks before it closes the old version, which is often still open in the tray. Cancel stops this setup.
        !insertmacro CheckIfAppIsRunning "$R0\${ELECTRON_BINARY}" "${PRODUCTNAME}"
        DetailPrint "Removing the previous version..."
        ; "_?=" makes it run in place, so that ExecWait really waits. It must come last and without quotes.
        ClearErrors
        ExecWait '"$R0\${ELECTRON_UNINSTALLER}" /currentuser /S _?=$R0' $R1
        ${IfNot} ${Errors}
        ${AndIf} $R1 = 0
          ; Run in place, it cannot delete itself. The folder only goes when it is empty.
          Delete "$R0\${ELECTRON_UNINSTALLER}"
          RMDir "$R0"
        ${Else}
          DetailPrint "The previous version could not be removed. You can uninstall it in Windows Settings."
        ${EndIf}
      ${EndIf}
    ${EndIf}
  ${EndIf}
  ClearErrors
  Pop $R2
  Pop $R1
  Pop $R0
!macroend
