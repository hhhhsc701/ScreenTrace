Target x86-unicode
RequestExecutionLevel admin

!include "MUI2.nsh"
!include "WinVer.nsh"
!include "x64.nsh"

Name "ScreenTrace"
OutFile "${SETUP_OUTPUT}"
SetCompressor /SOLID lzma
ShowInstDetails show

VIProductVersion "${PACKAGE_VERSION}"
VIAddVersionKey "ProductName" "ScreenTrace"
VIAddVersionKey "FileDescription" "ScreenTrace Installer"
VIAddVersionKey "LegalCopyright" ""
VIAddVersionKey "FileVersion" "${PACKAGE_VERSION}"
VIAddVersionKey "ProductVersion" "${PACKAGE_VERSION}"

!define MUI_ICON "ScreenTrace.ico"
!define MUI_WELCOMEPAGE_TEXT "$(SetupWelcome)"
!define MUI_FINISHPAGE_TEXT "$(SetupFinish)"
!insertmacro MUI_PAGE_WELCOME
!insertmacro MUI_PAGE_INSTFILES
!insertmacro MUI_PAGE_FINISH
!insertmacro MUI_LANGUAGE "English"
!insertmacro MUI_LANGUAGE "SimpChinese"

LangString SetupWelcome ${LANG_ENGLISH} "Install or update ScreenTrace. Before continuing, exit any running ScreenTrace instance from the system tray."
LangString SetupWelcome ${LANG_SIMPCHINESE} "安装或更新 ScreenTrace。继续前请先从系统托盘退出正在运行的 ScreenTrace。"
LangString SetupFinish ${LANG_ENGLISH} "ScreenTrace is installed. Open ScreenTrace (MSIX) from the Start menu."
LangString SetupFinish ${LANG_SIMPCHINESE} "ScreenTrace 安装完成。请从开始菜单打开 ScreenTrace (MSIX)。"
LangString WindowsRequired ${LANG_ENGLISH} "ScreenTrace requires Windows 11 x64."
LangString WindowsRequired ${LANG_SIMPCHINESE} "ScreenTrace 需要 Windows 11 x64。"
LangString SetupFailed ${LANG_ENGLISH} "Windows could not install ScreenTrace. See the setup details for the error."
LangString SetupFailed ${LANG_SIMPCHINESE} "Windows 无法安装 ScreenTrace。请查看安装详细信息中的错误。"

Function .onInit
  ${IfNot} ${IsNativeAMD64}
  ${OrIfNot} ${AtLeastBuild} 22000
    IfSilent unsupported
    MessageBox MB_OK|MB_ICONSTOP "$(WindowsRequired)"
    unsupported:
    SetErrorLevel 1
    Abort
  ${EndIf}
FunctionEnd

Section
  InitPluginsDir
  SetOutPath "$PLUGINSDIR"
  ClearErrors
  File /oname=ScreenTrace.msix "${MSIX_PATH}"
  IfErrors installation_failed

  ; Pass the path as data so characters in the user profile cannot alter the command.
  System::Call 'kernel32::SetEnvironmentVariableW(w "SCREENTRACE_SETUP_MSIX", w "$PLUGINSDIR\ScreenTrace.msix") i.r0'
  StrCmp $0 0 installation_failed

  ; The NSIS launcher is 32-bit, so Sysnative launches the inbox 64-bit PowerShell.
  nsExec::ExecToLog `"$WINDIR\Sysnative\WindowsPowerShell\v1.0\powershell.exe" -NoLogo -NoProfile -NonInteractive -Command "Import-Module (Join-Path $$PSHOME 'Modules\Appx\Appx.psd1') -ErrorAction Stop; Appx\Add-AppxPackage -Path $$env:SCREENTRACE_SETUP_MSIX -AllowUnsigned -ErrorAction Stop"`
  Pop $0
  Delete "$PLUGINSDIR\ScreenTrace.msix"
  StrCmp $0 0 installation_done
  DetailPrint "Add-AppxPackage exited with $0."

  installation_failed:
  IfSilent stop_installation
  MessageBox MB_OK|MB_ICONSTOP "$(SetupFailed)"
  stop_installation:
  SetErrorLevel 1
  Abort

  installation_done:
SectionEnd
