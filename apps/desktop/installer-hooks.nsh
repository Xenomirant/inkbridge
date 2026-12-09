; Hooks for the Windows installer (Tauri NSIS, per user). The command line
; host ships beside the app (ADR-0016): make it usable in new terminals, and
; stop any running host before files are replaced or removed.

!macro NSIS_HOOK_PREINSTALL
  IfFileExists "$INSTDIR\inkbridge-host.exe" 0 +2
    nsExec::Exec '"$INSTDIR\inkbridge-host.exe" --stop'
!macroend

!macro NSIS_HOOK_POSTINSTALL
  nsExec::Exec '"$INSTDIR\inkbridge-host.exe" --add-to-path'
!macroend

!macro NSIS_HOOK_PREUNINSTALL
  nsExec::Exec '"$INSTDIR\inkbridge-host.exe" --remove-service'
  nsExec::Exec '"$INSTDIR\inkbridge-host.exe" --stop'
  nsExec::Exec '"$INSTDIR\inkbridge-host.exe" --remove-from-path'
!macroend
