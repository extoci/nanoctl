; Per-user Windows x64 installer. Never use the published app's keys or paths.
Target amd64-unicode
RequestExecutionLevel user
!include LogicLib.nsh
!define APP "nanoctl Pre-alpha"
!define KEY "Software\Microsoft\Windows\CurrentVersion\Uninstall\nanoctl-prealpha"
!define EXE "nanoctl.exe"
!define ROOT "$LOCALAPPDATA\Programs\${APP}"
Name "${APP}"
OutFile "${OUTPUT}"
Icon "..\desktop\assets\icon.ico"
UninstallIcon "..\desktop\assets\icon.ico"
SetCompressor /SOLID lzma
SetCompressorDictSize 32
BrandingText " "
AutoCloseWindow true
ShowInstDetails nevershow
ShowUninstDetails nevershow
Page instfiles
UninstPage uninstConfirm
UninstPage instfiles
UninstallText "Uninstall nanoctl Pre-alpha? This stops the test host and deletes its local data."
VIProductVersion "0.1.0.0"
VIAddVersionKey "ProductName" "${APP}"
VIAddVersionKey "FileDescription" "${APP} Setup"
VIAddVersionKey "FileVersion" "0.1.0"
VIAddVersionKey "LegalCopyright" "nanoctl contributors"

!macro begin
    SetShellVarContext current
    StrCpy $INSTDIR "${ROOT}"
    System::Call 'kernel32::CreateMutexW(p 0, i 0, w "Local\nanoctl-prealpha-setup") p.r0 ?e'
    Pop $1
    ${If} $1 == 183
        Abort "Another setup is running."
    ${EndIf}
    ReadRegStr $2 HKCU "${KEY}" "InstallLocation"
    ${If} ${FileExists} "$INSTDIR\*.*"
    ${AndIf} $2 != "$INSTDIR"
        Abort "The install folder is already in use."
    ${EndIf}
    ; A running executable cannot be opened for writing. Leave its host alone.
    ${If} ${FileExists} "$INSTDIR\${EXE}"
        ClearErrors
        FileOpen $0 "$INSTDIR\${EXE}" a
        ${If} ${Errors}
            MessageBox MB_OK|MB_ICONEXCLAMATION "Close nanoctl Pre-alpha and try again." /SD IDOK
            Abort
        ${EndIf}
        FileClose $0
    ${EndIf}
!macroend

Section
    !insertmacro begin
    ClearErrors
    SetOutPath "$INSTDIR"
    IfErrors busy
    DetailPrint "Installing nanoctl Pre-alpha"
    Delete "$INSTDIR\next.exe"
    IfErrors busy
    File /oname=next.exe "${PAYLOAD}"
    IfErrors busy
    ClearErrors
    ${If} ${FileExists} "$INSTDIR\${EXE}"
        Delete "$INSTDIR\previous.exe"
        Rename "$INSTDIR\${EXE}" "$INSTDIR\previous.exe"
        IfErrors busy
    ${EndIf}
    Rename "$INSTDIR\next.exe" "$INSTDIR\${EXE}"
    IfErrors restore
    WriteUninstaller "$INSTDIR\Uninstall.exe"
    CreateShortcut "$SMPROGRAMS\${APP}.lnk" "$INSTDIR\${EXE}"
    WriteRegStr HKCU "${KEY}" "DisplayName" "${APP}"
    WriteRegStr HKCU "${KEY}" "DisplayVersion" "0.1.0"
    WriteRegStr HKCU "${KEY}" "Publisher" "nanoctl"
    WriteRegStr HKCU "${KEY}" "InstallLocation" "$INSTDIR"
    WriteRegStr HKCU "${KEY}" "DisplayIcon" '"$INSTDIR\${EXE}",0'
    WriteRegStr HKCU "${KEY}" "UninstallString" '"$INSTDIR\Uninstall.exe"'
    WriteRegDWORD HKCU "${KEY}" "NoModify" 1
    WriteRegDWORD HKCU "${KEY}" "NoRepair" 1
    IfErrors registration_failed
    Delete "$INSTDIR\previous.exe"
    IfSilent done
    Exec '"$INSTDIR\${EXE}"'
    IfErrors 0 +2
    MessageBox MB_OK|MB_ICONEXCLAMATION "Setup finished. Open nanoctl Pre-alpha from Start."
    Goto done
registration_failed:
    Delete "$INSTDIR\${EXE}"
    ${IfNot} ${FileExists} "$INSTDIR\previous.exe"
        Delete "$SMPROGRAMS\${APP}.lnk"
        DeleteRegKey HKCU "${KEY}"
        Delete "$INSTDIR\Uninstall.exe"
    ${EndIf}
restore:
    Rename "$INSTDIR\previous.exe" "$INSTDIR\${EXE}"
busy:
    Delete "$INSTDIR\next.exe"
    Abort "Could not install nanoctl Pre-alpha. Close the app and try again."
done:
SectionEnd

Section "Uninstall"
    !insertmacro begin
    SetOutPath "$TEMP"
    ClearErrors
    ExecWait '"$INSTDIR\${EXE}" --remove-host' $0
    ${If} ${Errors}
    ${OrIf} $0 != 0
        Abort "Could not stop the test host. Close nanoctl Pre-alpha and try again."
    ${EndIf}
    Delete "$INSTDIR\${EXE}"
    IfErrors 0 +2
    Abort "Close nanoctl Pre-alpha and try again."
    Delete "$SMPROGRAMS\${APP}.lnk"
    DeleteRegKey HKCU "${KEY}"
    Delete "$INSTDIR\Uninstall.exe"
    RMDir "$INSTDIR"
SectionEnd
