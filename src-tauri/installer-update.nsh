; One-step update. When an older version is installed, this setup only asks "Update?" and replaces its files: no wizard
; and no "uninstall first?" page. The app opens again when it is done. A first install, the same version and an older
; version still get the normal pages.
;
; Tauri's installer has the parts: "passive" mode (/P) shows only the progress bar, and "update" mode (/UPDATE) never
; uninstalls and leaves shortcuts alone. They are switched on here for a setup that somebody simply double-clicked.
; Needs @tauri-apps/cli 2.13.0 or later, the first with NSIS_HOOK_PREFINISHPAGE.

; Runs once the installer's window exists and before its first page (a silent install has no window and skips it).
!define MUI_CUSTOMFUNCTION_GUIINIT OfferUpdateInPlace

Var UpdateInPlace ; 1 when this setup switched the two modes on itself

; Tauri's template places this hook outside any function, after its own variables are declared.
!macro NSIS_HOOK_PREFINISHPAGE
  Function OfferUpdateInPlace
    ; Started by an updater, which has already chosen the modes. This looks at the command line and not at $UpdateMode,
    ; because a customised template may set that variable for every existing install.
    ${If} $PassiveMode = 1
      Return
    ${EndIf}
    ${GetOptions} $CMDLINE "/UPDATE" $0
    ${IfNot} ${Errors}
      Return
    ${EndIf}
    ReadRegStr $0 SHCTX "${UNINSTKEY}" "DisplayVersion"
    ${If} $0 == ""
      Return
    ${EndIf}
    nsis_tauri_utils::SemverCompare "${VERSION}" $0
    Pop $1
    ${If} $1 <> 1
      Return
    ${EndIf}
    MessageBox MB_OKCANCEL|MB_ICONQUESTION "Update ${PRODUCTNAME} $0 to ${VERSION}?$\r$\n$\r$\nYour settings are kept. ${PRODUCTNAME} closes while it updates and opens again afterwards." IDOK +2
      Quit
    StrCpy $UpdateInPlace 1
    StrCpy $PassiveMode 1
    StrCpy $UpdateMode 1
  FunctionEnd
!macroend

; At the end of the install step: open the new version (as the person, not as administrator).
!macro ReopenAfterUpdate
  ${If} $UpdateInPlace = 1
    nsis_tauri_utils::RunAsUser "$INSTDIR\${MAINBINARYNAME}.exe" ""
  ${EndIf}
!macroend

!macro NSIS_HOOK_POSTINSTALL
  !insertmacro ReopenAfterUpdate
!macroend
