; TidaLunar Windows installer.
;
; Variability injected via -D defines from `cargo xtask package`:
;   ${VERSION}      e.g. 0.0.4-alpha - DisplayVersion + filename
;   ${ARCH}         x64 | arm64      - output filename (Windows arch token)
;   ${PAYLOAD_7Z}   absolute path to the pre-built solid payload.7z
;   ${SEVENZR_EXE}  absolute path to the official 7zr.exe to embed + ship
;   ${PAYLOAD_KB}   decompressed payload size in KB, for AddSize
;   ${OUT_DIR}      absolute path to target/installer/, OutFile destination
;   ${JOURNAL_FILE} ${JOURNAL_TMP} ${STAGING_DIR}  the updater's names in $INSTDIR, from
;                   updater-contract

; An undefined ${NAME} compiles as its literal text, without an error: the installer would look
; for a file of that name and never see the updater's.
!ifndef JOURNAL_FILE
  !error "JOURNAL_FILE comes from cargo xtask package (-DJOURNAL_FILE=...)"
!endif
!ifndef JOURNAL_TMP
  !error "JOURNAL_TMP comes from cargo xtask package (-DJOURNAL_TMP=...)"
!endif
!ifndef STAGING_DIR
  !error "STAGING_DIR comes from cargo xtask package (-DSTAGING_DIR=...)"
!endif

Unicode true

; The bundle is pre-compressed into payload.7z by `cargo xtask package` using
; multithreaded 7-Zip (solid LZMA2), then unpacked at install time by the
; embedded official 7zr.exe. 7-Zip's LZMA2 is smaller (newer codec + executable
; filter) and ~2x faster to build than makensis' single-threaded builtin LZMA on
; the CEF payload. makensis then only needs cheap zlib for the small stub files;
; the already-compressed .7z is stored verbatim (SetCompress off around it).
SetCompressor zlib

!include "MUI2.nsh"
!include "LogicLib.nsh"
!include "FileFunc.nsh"

Name           "TidaLunar"
RequestExecutionLevel user
InstallDir     "$LOCALAPPDATA\Programs\TidaLunar"
OutFile        "${OUT_DIR}\tidalunar_${VERSION}_${ARCH}.exe"
Icon           "..\..\tidaluna.ico"
UninstallIcon  "..\..\tidaluna.ico"

; SetShellVarContext default is `current` for per-user installs (matches our
; RequestExecutionLevel user). It is NOT a global directive: placing it at
; top level fails makensis. No code path here needs `all`; we never call it.

VIProductVersion "${VERSION_NUMERIC}"
VIAddVersionKey  "ProductName"     "TidaLunar"
VIAddVersionKey  "FileDescription" "TidaLunar Windows Installer"
VIAddVersionKey  "FileVersion"     "${VERSION}"
VIAddVersionKey  "ProductVersion"  "${VERSION}"
VIAddVersionKey  "CompanyName"     "Inrixia"
VIAddVersionKey  "LegalCopyright"  "TidaLunar contributors. Licensed under Ms-PL."

!define MUI_ICON   "..\..\tidaluna.ico"
!define MUI_UNICON "..\..\tidaluna.ico"

!insertmacro MUI_PAGE_WELCOME
!insertmacro MUI_PAGE_LICENSE "LICENSE.txt"
!insertmacro MUI_PAGE_INSTFILES

; The files are in place by the finish page, whose Run box starts the app: the install lock goes
; first, the app reading a held one as an update under way and exiting.
!define MUI_PAGE_CUSTOMFUNCTION_PRE ReleaseInstallMutex
!define MUI_FINISHPAGE_RUN "$INSTDIR\tidalunar.exe"
!define MUI_FINISHPAGE_RUN_TEXT "Run TidaLunar"
!define MUI_FINISHPAGE_SHOWREADME ""
!define MUI_FINISHPAGE_SHOWREADME_TEXT "Create Desktop shortcut"
!define MUI_FINISHPAGE_SHOWREADME_FUNCTION CreateDesktopShortcut
!insertmacro MUI_PAGE_FINISH

!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES

!insertmacro MUI_LANGUAGE "English"

; SID retrieval (fail-closed). Sets $9 = current user's SID string.
; Single source of truth for both install and uninstall via macro generation.
!macro DefineGetCurrentUserSid un
Function ${un}GetCurrentUserSid
  Push $0   ; process token / scratch
  Push $1   ; allocated TOKEN_USER buffer pointer
  Push $2   ; ConvertSidToStringSidW out pointer
  Push $4   ; required token-info length (kept separate from $1)
  Push $5   ; scratch return values

  System::Call 'kernel32::GetCurrentProcess() p .r0'
  System::Call 'advapi32::OpenProcessToken(p r0, i 8, *p .r0) i .r5'
  IntCmp $5 0 sid_fail

  ; First call: size the buffer. Required length lands in $4 (kept distinct
  ; from $1 - System::Alloc clobbers its size argument with the result).
  System::Call 'advapi32::GetTokenInformation(p r0, i 1, p 0, i 0, *i .r4)'
  System::Alloc $4
  Pop $1

  System::Call 'advapi32::GetTokenInformation(p r0, i 1, p r1, i r4, *i .r5) i .r5'
  System::Call 'kernel32::CloseHandle(p r0)'
  IntCmp $5 0 sid_fail_freebuf

  ; TOKEN_USER's first field is SID_AND_ATTRIBUTES whose first field is PSID.
  System::Call '*$1(p .r0)'

  System::Call 'advapi32::ConvertSidToStringSidW(p r0, *p .r2) i .r5'
  IntCmp $5 0 sid_fail_freebuf
  ; lstrcpynW stops at the NUL. A struct read `*$2(&wN .r9)` copies all N wchars first, past the
  ; end of this short buffer, and faults whenever the heap region ends within those bytes.
  System::Call 'kernel32::lstrcpynW(w .r9, p r2, i ${NSIS_MAX_STRLEN})'
  System::Call 'kernel32::LocalFree(p r2)'
  StrCmp $9 "" sid_fail_freebuf
  System::Free $1
  Pop $5
  Pop $4
  Pop $2
  Pop $1
  Pop $0
  Return

sid_fail_freebuf:
  System::Free $1
sid_fail:
  Pop $5
  Pop $4
  Pop $2
  Pop $1
  Pop $0
  MessageBox MB_OK|MB_ICONSTOP "Could not determine user identity for install lock. Aborting."
  Abort
FunctionEnd
!macroend

!insertmacro DefineGetCurrentUserSid ""
!insertmacro DefineGetCurrentUserSid "un."

; ProbeExclusive opens a path for write with no sharing: error 32 is another process
; holding it, error 5 a refusal (read-only, ACL on the file) that the extraction and
; RMDir /r get past, and a missing path is free. Any other error stops with its code.
; In:  $R0 = path. Out: $0 = 1 if free or refused, 0 if locked.
!macro DefineProbeExclusive un
Function ${un}ProbeExclusive
  System::Call 'kernel32::CreateFileW(w R0, i 0x40000000, i 0, p 0, i 3, i 0x80, p 0) p .r1 ?e'
  Pop $0
  IntCmp $1 -1 0 probe_opened probe_opened
  IntCmp $0 32 probe_locked                      ; ERROR_SHARING_VIOLATION
  IntCmp $0 5 probe_free                         ; ERROR_ACCESS_DENIED
  IntCmp $0 2 probe_free                         ; ERROR_FILE_NOT_FOUND
  IntCmp $0 3 probe_free                         ; ERROR_PATH_NOT_FOUND
  MessageBox MB_OK|MB_ICONSTOP "Cannot open $R0 for writing (Windows error $0)."
  Abort
  probe_opened:
    System::Call 'kernel32::CloseHandle(p r1)'
  probe_free:
    StrCpy $0 1
    Return
  probe_locked:
    StrCpy $0 0
FunctionEnd
!macroend

!insertmacro DefineProbeExclusive ""
!insertmacro DefineProbeExclusive "un."

; ProbeOrRetry, a macro, calls ProbeExclusive (with the right namespace
; prefix) and jumps to `retry` if the path is locked. Must live inside a
; function that has a `retry:` label and uses $R0 as the probe-target slot.
!macro ProbeOrRetry un path
  StrCpy $R0 "${path}"
  Call ${un}ProbeExclusive
  StrCmp $0 0 retry
!macroend

; WaitForHandleRelease waits until no file of probe_exclusive_access's set
; (updater/src/process.rs) nor updater.exe is locked, aborting once the retry
; budget below runs out.
!macro DefineWaitForHandleRelease un
Function ${un}WaitForHandleRelease
  StrCpy $R3 0
  loop:
    !insertmacro ProbeOrRetry "${un}" "$INSTDIR\tidalunar.exe"
    !insertmacro ProbeOrRetry "${un}" "$INSTDIR\updater.exe"
    !insertmacro ProbeOrRetry "${un}" "$INSTDIR\libcef.dll"
    !insertmacro ProbeOrRetry "${un}" "$INSTDIR\chrome_elf.dll"
    !insertmacro ProbeOrRetry "${un}" "$INSTDIR\libEGL.dll"
    !insertmacro ProbeOrRetry "${un}" "$INSTDIR\libGLESv2.dll"
    !insertmacro ProbeOrRetry "${un}" "$INSTDIR\bun.exe"
    !insertmacro ProbeOrRetry "${un}" "$INSTDIR\cef\libcef.dll"
    !insertmacro ProbeOrRetry "${un}" "$INSTDIR\cef\chrome_elf.dll"
    !insertmacro ProbeOrRetry "${un}" "$INSTDIR\cef\libEGL.dll"
    !insertmacro ProbeOrRetry "${un}" "$INSTDIR\cef\libGLESv2.dll"
    !insertmacro ProbeOrRetry "${un}" "$INSTDIR\bin\cef\libcef.dll"
    !insertmacro ProbeOrRetry "${un}" "$INSTDIR\bin\cef\chrome_elf.dll"
    !insertmacro ProbeOrRetry "${un}" "$INSTDIR\bin\cef\libEGL.dll"
    !insertmacro ProbeOrRetry "${un}" "$INSTDIR\bin\cef\libGLESv2.dll"
    !insertmacro ProbeOrRetry "${un}" "$INSTDIR\bin\bun.exe"
    Goto done
  retry:
    Sleep 500
    IntOp $R3 $R3 + 1
    IntCmp $R3 20 give_up loop loop
  give_up:
    MessageBox MB_OK|MB_ICONSTOP "TidaLunar processes are still holding files open. Close TidaLunar and retry."
    Abort
  done:
FunctionEnd
!macroend

!insertmacro DefineWaitForHandleRelease ""
!insertmacro DefineWaitForHandleRelease "un."

; AcquireInstallMutex owns the mutex through WaitForSingleObject.
; Caller must have called Get(un.)CurrentUserSid first ($9 = SID).
; Labels are local to the calling function/section scope: the same macro
; can be inserted in both .onInit and Section "Uninstall" without conflict.
; Contention message is parameterised since install/uninstall phrase it
; differently.
;
; The mutex lives in the updater's private namespace, INSTALL_NAMESPACE: its SID
; boundary bars other accounts from creating it, its descriptor (us + SYSTEM)
; from opening it. Built once, before the retry label, and left open until exit.
; Must match NAMESPACE in updater/src/lock.rs.
;
; Earlier installers, uninstallers and updaters lock LEGACY_INSTALL_LOCK plus the
; SID, and an in-app update never replaces Uninstall.exe: once the namespace lock
; is ours, that name is taken too, for an earlier build to find, and an earlier
; build of this account holding it is contention. Any account can claim a Global\
; name: a failed create, or a holder whose owner is neither our user nor our
; token's default owner, does not block. Must match LEGACY_PREFIX in updater/src/lock.rs.
!define INSTALL_NAMESPACE "TidaLunarInstall"
!define LEGACY_INSTALL_LOCK "Global\TidaLunarInstallLock-"
; The SECURITY_ATTRIBUTES below is DWORD + pointer + BOOL with no padding, which
; holds only for the 32-bit stub xtask builds.
!if ${NSIS_PTR_SIZE} != 4
  !error "AcquireInstallMutex lays SECURITY_ATTRIBUTES out for a 32-bit stub"
!endif
!macro AcquireInstallMutex contention_message
  System::Call 'advapi32::ConvertStringSidToSidW(w r9, *p .r7) i .r3'   ; $7 = our PSID
  IntCmp $3 0 mutex_create_failed
  System::Call 'advapi32::ConvertStringSecurityDescriptorToSecurityDescriptorW(w "D:P(A;;GA;;;$9)(A;;GA;;;SY)", i 1, *p .r6, p 0) i .r3'   ; i 1 = SDDL_REVISION_1
  IntCmp $3 0 mutex_create_failed
  System::Call '*(i 12, p r6, i 0) p .r8'                               ; $8 = SECURITY_ATTRIBUTES
  System::Call 'kernel32::CreateBoundaryDescriptorW(w "${INSTALL_NAMESPACE}", i 0) p .r3'
  IntCmp $3 0 mutex_create_failed
  System::Call 'kernel32::AddSIDToBoundaryDescriptor(*p r3r3, p r7) i .r4'
  IntCmp $4 0 mutex_create_failed
  System::Call 'kernel32::CreatePrivateNamespaceW(p r8, p r3, w "${INSTALL_NAMESPACE}") p .r4 ?e'
  Pop $5
  IntCmp $4 0 0 mutex_namespace_ready mutex_namespace_ready
  IntCmp $5 183 0 mutex_create_failed mutex_create_failed               ; ERROR_ALREADY_EXISTS
  System::Call 'kernel32::OpenPrivateNamespaceW(p r3, w "${INSTALL_NAMESPACE}") p .r4'
  IntCmp $4 0 mutex_create_failed
  mutex_namespace_ready:
  System::Call 'kernel32::DeleteBoundaryDescriptor(p r3)'
  mutex_acquire:
    System::Call 'kernel32::CreateMutexW(p r8, i 0, w "${INSTALL_NAMESPACE}\Lock") p .r2'
    IntCmp $2 0 mutex_create_failed mutex_try_wait mutex_try_wait
  mutex_create_failed:
    MessageBox MB_OK|MB_ICONSTOP "Failed to create install lock. Aborting."
    Abort
  mutex_try_wait:
    System::Call 'kernel32::WaitForSingleObject(p r2, i 0) i .r3'
    IntCmp $3 0   mutex_legacy                   ; WAIT_OBJECT_0
    IntCmp $3 128 mutex_legacy                   ; WAIT_ABANDONED
    System::Call 'kernel32::CloseHandle(p r2)'
    StrCpy $2 0
  mutex_contended:
    MessageBox MB_RETRYCANCEL|MB_ICONEXCLAMATION \
      "${contention_message}" \
      /SD IDCANCEL IDRETRY mutex_acquire
    Abort
  ; Our descriptor lets a limited earlier build open what an elevated run creates.
  ; Null for an object we may not open or of another type: proceed.
  mutex_legacy:
    System::Call 'kernel32::CreateMutexW(p r8, i 0, w "${LEGACY_INSTALL_LOCK}$9") p .R1'
    IntCmp $R1 0 mutex_proceed
    System::Call 'kernel32::WaitForSingleObject(p R1, i 0) i .r3'
    IntCmp $3 0   mutex_proceed                  ; held until exit, like $2
    IntCmp $3 128 mutex_proceed
    StrCpy $R2 0                                 ; 1 once the holder's owner is ours
    IntCmp $3 258 0 mutex_legacy_close mutex_legacy_close   ; WAIT_TIMEOUT
    ; i 6 = SE_KERNEL_OBJECT, i 1 = OWNER_SECURITY_INFORMATION; $R4 points into $R5.
    System::Call 'advapi32::GetSecurityInfo(p R1, i 6, i 1, *p .R4, p 0, p 0, p 0, *p .R5) i .r3'
    IntCmp $3 0 0 mutex_legacy_close mutex_legacy_close
    System::Call 'advapi32::EqualSid(p R4, p r7) i .r3'
    IntCmp $3 0 0 mutex_legacy_ours mutex_legacy_ours
    ; An earlier build run elevated stamps its token's default owner instead.
    System::Call 'kernel32::GetCurrentProcess() p .r3'
    System::Call 'advapi32::OpenProcessToken(p r3, i 8, *p .R6) i .r3'   ; i 8 = TOKEN_QUERY
    IntCmp $3 0 mutex_legacy_owner_read
    System::Call 'advapi32::GetTokenInformation(p R6, i 4, p 0, i 0, *i .r4)'   ; i 4 = TokenOwner
    IntCmp $4 0 mutex_legacy_token_close
    System::Alloc $4
    Pop $R7
    System::Call 'advapi32::GetTokenInformation(p R6, i 4, p R7, i r4, *i .r4) i .r3'
    IntCmp $3 0 mutex_legacy_owner_free
    System::Call '*$R7(p .r4)'                   ; TOKEN_OWNER's only field is its PSID
    System::Call 'advapi32::EqualSid(p R4, p r4) i .r3'
    IntCmp $3 0 mutex_legacy_owner_free
    StrCpy $R2 1
  mutex_legacy_owner_free:
    System::Free $R7
  mutex_legacy_token_close:
    System::Call 'kernel32::CloseHandle(p R6)'
    Goto mutex_legacy_owner_read
  mutex_legacy_ours:
    StrCpy $R2 1
  mutex_legacy_owner_read:
    System::Call 'kernel32::LocalFree(p R5)'
  mutex_legacy_close:
    System::Call 'kernel32::CloseHandle(p R1)'
    StrCpy $R1 0
    IntCmp $R2 1 0 mutex_proceed mutex_proceed
    ; Owned by this thread, alive through the Retry box: released, not just closed.
    System::Call 'kernel32::ReleaseMutex(p r2)'
    System::Call 'kernel32::CloseHandle(p r2)'
    StrCpy $2 0
    Goto mutex_contended
  mutex_proceed:
!macroend

Var InstallMutex
Var LegacyInstallMutex
Var WizardMarker

; Present while the wizard pages wait on the user: an app launched meanwhile finds the install lock
; held, and this tells it the installer holds it. Gone before the install section kills what runs
; from $INSTDIR, and before the lock. Must match WIZARD_LEAF in src/updater/install_wizard.rs.
!define WIZARD_MARKER "Wizard"

; .onInit runs before any UI. It takes the mutex (fail-closed on SID lookup),
; then discards a pending updater journal that would interfere with this
; install, aborting when the discard is declined or leaves the file on disk.
Function .onInit
  Call GetCurrentUserSid                         ; sets $9 = SID, aborts on failure
  !insertmacro AcquireInstallMutex "Another TidaLunar installer or updater is running.$\nClick Retry once it finishes."
  ; $2 holds the owned mutex handle, $R1 the legacy one or 0; OS releases on process exit.
  ; Kept apart for the finish page: the install section reuses $2.
  StrCpy $InstallMutex $2
  StrCpy $LegacyInstallMutex $R1
  ; Only its existence is read. A failed create leaves 0, and an app launched meanwhile leaves in
  ; silence.
  System::Call 'kernel32::CreateMutexW(p r8, i 0, w "${INSTALL_NAMESPACE}\${WIZARD_MARKER}") p .r3'
  StrCpy $WizardMarker $3

  ; Discard any incomplete updater transaction, keeping post-install recovery
  ; from undoing this install. Verified delete: Delete failure (AV held,
  ; ACL block) leaves the file on disk; we abort if the file persists.
  IfFileExists "$INSTDIR\${JOURNAL_FILE}" 0 journal_clear
    MessageBox MB_YESNO|MB_ICONEXCLAMATION \
      "TidaLunar has a pending update transaction.$\nContinue and discard it?$\n$\n(Recommended: cancel and start TidaLunar once, which finishes or undoes it, then re-run the installer. If TidaLunar refuses to start, continue here.)" \
      /SD IDNO IDYES journal_discard
    Abort
  journal_discard:
    ClearErrors
    Delete "$INSTDIR\${JOURNAL_FILE}"
    Delete "$INSTDIR\${JOURNAL_TMP}"
    RMDir /r "$INSTDIR\${STAGING_DIR}"
    IfFileExists "$INSTDIR\${JOURNAL_FILE}" journal_discard_failed journal_clear
  journal_discard_failed:
    MessageBox MB_OK|MB_ICONSTOP \
      "Failed to discard pending update journal at $INSTDIR\${JOURNAL_FILE}. Close TidaLunar and any antivirus blocker, then retry."
    Abort
  journal_clear:
FunctionEnd

; On the thread that took both in .onInit, which owns them: released, then closed.
Function ReleaseInstallMutex
  StrCmp $LegacyInstallMutex 0 legacy_released
    System::Call 'kernel32::ReleaseMutex(p $LegacyInstallMutex)'
    System::Call 'kernel32::CloseHandle(p $LegacyInstallMutex)'
    StrCpy $LegacyInstallMutex 0
  legacy_released:
  StrCmp $InstallMutex 0 mutex_released
    System::Call 'kernel32::ReleaseMutex(p $InstallMutex)'
    System::Call 'kernel32::CloseHandle(p $InstallMutex)'
    StrCpy $InstallMutex 0
  mutex_released:
FunctionEnd

Function ReleaseWizardMarker
  StrCmp $WizardMarker 0 marker_released
    System::Call 'kernel32::CloseHandle(p $WizardMarker)'
    StrCpy $WizardMarker 0
  marker_released:
FunctionEnd

Function CreateDesktopShortcut
  CreateShortCut "$DESKTOP\TidaLunar.lnk" "$INSTDIR\tidalunar.exe" "" "$INSTDIR\tidalunar.exe" 0
FunctionEnd

Section "TidaLunar" SecMain
  SectionIn RO
  SetOutPath $INSTDIR

  ; Before the kill below: a launch reading the marker after it would keep its exe and libcef
  ; loaded behind a notice, out of the kill's reach, and the extraction could not replace them.
  Call ReleaseWizardMarker

  ; 1. Stop running TidaLunar + its updater. Path-scoped via tracked .ps1
  ;    extracted to $PLUGINSDIR. taskkill /IM by image name would terminate
  ;    foreign Adobe/Office/Brave updater.exe processes. The .ps1 uses
  ;    StartsWith with a trailing-backslash boundary: sibling installs
  ;    like ...\TidaLunar-beta\ are untouched.
  SetOutPath $PLUGINSDIR
  File "kill-installdir-procs.ps1"
  SetOutPath $INSTDIR
  nsExec::ExecToLog 'powershell.exe -NoProfile -ExecutionPolicy Bypass -WindowStyle Hidden \
    -File "$PLUGINSDIR\kill-installdir-procs.ps1" -InstallDir "$INSTDIR"'

  ; 2. Wait for kernel to release write handles. Probe set includes
  ;    updater.exe (we're about to overwrite + execute it).
  Call WaitForHandleRelease

  ; 3. Re-check journal - legacy updaters not yet honoring the install
  ;    mutex could have started AFTER .onInit and been killed mid-write
  ;    by step 1. Verified delete; abort on persistence.
  IfFileExists "$INSTDIR\${JOURNAL_FILE}" 0 journal_recheck_clear
    DetailPrint "Discarding journal written after .onInit (legacy updater transition guard)."
    Delete "$INSTDIR\${JOURNAL_FILE}"
    Delete "$INSTDIR\${JOURNAL_TMP}"
    RMDir /r "$INSTDIR\${STAGING_DIR}"
    IfFileExists "$INSTDIR\${JOURNAL_FILE}" journal_recheck_failed journal_recheck_clear
  journal_recheck_failed:
    DetailPrint "Failed to discard journal at recheck; aborting install."
    FileOpen $1 "$INSTDIR\install-cleanup-warning.log" w
    FileWrite $1 "journal recheck failed: file remains at $INSTDIR\${JOURNAL_FILE}$\r$\n"
    FileClose $1
    MessageBox MB_OK|MB_ICONSTOP \
      "Could not discard pending update journal. Close TidaLunar processes and antivirus blockers, then retry."
    Abort
  journal_recheck_clear:

  ; 4. Save old manifest aside for cleanup to compare old vs new.
  ;
  ; Idempotency guard: if manifest.old.json from a previous failed cleanup
  ; still exists, run cleanup against it FIRST, using the still-current
  ; manifest.json. Catches files removed between v1->v2 (preserved when v2's
  ; cleanup failed), keeping the chained v1->v2->v3 install from stranding them.
  ; Best-effort: drop the stale backup either way.
  IfFileExists "$INSTDIR\manifest.old.json" 0 manifest_save
  IfFileExists "$INSTDIR\manifest.json" 0 manifest_old_drop
    DetailPrint "Found leftover manifest.old.json from failed cleanup; retrying."
    nsExec::Exec '"$INSTDIR\updater.exe" --cleanup-stale --app-dir "$INSTDIR" \
                  --old-manifest "$INSTDIR\manifest.old.json" \
                  --new-manifest "$INSTDIR\manifest.json"'
    Pop $0
    ; Both error-string and any non-zero exit fall through to the unconditional drop below.
  manifest_old_drop:
    Delete "$INSTDIR\manifest.old.json"
  manifest_save:
    ClearErrors
    IfFileExists "$INSTDIR\manifest.json" 0 manifest_rename_done
      Rename "$INSTDIR\manifest.json" "$INSTDIR\manifest.old.json"
      IfErrors manifest_rename_failed manifest_rename_done
  manifest_rename_failed:
    DetailPrint "Could not preserve old manifest; cleanup will be skipped this run."
  manifest_rename_done:

  ; 5. Unpack new bundle. The payload ships as a solid .7z (built by
  ;    `cargo xtask package`) and is extracted over $INSTDIR by the embedded
  ;    official 7zr.exe. Overlay semantics match the old `File /r`: orphaned
  ;    files from a prior version survive and are cleaned in step 7. AddSize
  ;    accounts for the decompressed footprint, which NSIS cannot measure
  ;    inside the archive.
  AddSize ${PAYLOAD_KB}

  ; 7zr.exe + the already-compressed payload go to $PLUGINSDIR (auto-wiped on
  ; exit). SetCompress off keeps makensis from pointlessly recompressing the
  ; .7z; /oname pins the staged names regardless of the source basenames.
  SetOutPath $PLUGINSDIR
  File /oname=7zr.exe "${SEVENZR_EXE}"
  SetCompress off
  File /oname=payload.7z "${PAYLOAD_7Z}"
  SetCompress auto
  SetOutPath $INSTDIR

  nsExec::ExecToLog '"$PLUGINSDIR\7zr.exe" x "$PLUGINSDIR\payload.7z" -o"$INSTDIR" -y -bso0 -bsp0'
  Pop $0
  StrCmp $0 "error" payload_extract_failed
  IntCmp $0 0 payload_extract_ok payload_extract_failed payload_extract_failed
  payload_extract_failed:
    MessageBox MB_OK|MB_ICONSTOP \
      "Failed to unpack the TidaLunar payload (7zr result: $0). Close any antivirus blocker and retry."
    Abort
  payload_extract_ok:
  Delete "$PLUGINSDIR\payload.7z"

  ; 6. Post-copy write-handle probe: confirms File /r's write handles have
  ;    been released. NOT a proof of CreateProcess readiness - Defender
  ;    quarantine, AppLocker, or WDAC can still reject the launch
  ;    independently of file handles. The cleanup invocation below treats
  ;    nsExec failure as non-fatal (preserves manifest.old.json for retry);
  ;    that's the actual safety net for those cases.
  Call WaitForHandleRelease

  ; 7. Manifest-diff cleanup. Transactional: keep manifest.old.json if the
  ;    helper fails (launch failure, transient AV scan, version skew,
  ;    missing --cleanup-stale in older builds). Only delete on numeric
  ;    exit code 0. Guard against the literal string "error" pushed by
  ;    nsExec::Exec on launch failure (NSIS IntCmp coerces non-numeric
  ;    strings to 0 and would otherwise mask launch failures as success).
  IfFileExists "$INSTDIR\manifest.old.json" 0 skip_cleanup
    nsExec::Exec '"$INSTDIR\updater.exe" --cleanup-stale --app-dir "$INSTDIR" \
                  --old-manifest "$INSTDIR\manifest.old.json" \
                  --new-manifest "$INSTDIR\manifest.json"'
    Pop $0
    StrCmp $0 "error" cleanup_failed
    IntCmp $0 0 cleanup_succeeded cleanup_failed cleanup_failed
  cleanup_succeeded:
    Delete "$INSTDIR\manifest.old.json"
    Goto skip_cleanup
  cleanup_failed:
    DetailPrint "Cleanup helper failed (exit/result: $0); preserving manifest.old.json for next install attempt."
    ; In silent (/S) mode, DetailPrint is invisible - mirror to a log file.
    FileOpen $1 "$INSTDIR\install-cleanup-warning.log" w
    FileWrite $1 "cleanup-stale failed: $0$\r$\n"
    FileClose $1
  skip_cleanup:

  ; 8. Start Menu shortcut (always).
  CreateDirectory "$SMPROGRAMS\TidaLunar"
  CreateShortCut "$SMPROGRAMS\TidaLunar\TidaLunar.lnk" \
    "$INSTDIR\tidalunar.exe" "" "$INSTDIR\tidalunar.exe" 0

  ; 9. Add/Remove Programs registration (HKCU, per-user) + uninstaller.
  ${GetSize} "$INSTDIR" "/S=0K" $0 $1 $2
  WriteRegStr   HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\TidaLunar" "DisplayName"          "TidaLunar"
  WriteRegStr   HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\TidaLunar" "DisplayVersion"       "${VERSION}"
  WriteRegStr   HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\TidaLunar" "DisplayIcon"          "$INSTDIR\tidalunar.exe,0"
  WriteRegStr   HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\TidaLunar" "Publisher"            "Inrixia"
  WriteRegStr   HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\TidaLunar" "InstallLocation"      "$INSTDIR"
  WriteRegStr   HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\TidaLunar" "UninstallString"      '"$INSTDIR\Uninstall.exe"'
  WriteRegStr   HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\TidaLunar" "QuietUninstallString" '"$INSTDIR\Uninstall.exe" /S'
  WriteRegStr   HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\TidaLunar" "URLInfoAbout"         "https://github.com/Inrixia/TidaLuna"
  WriteRegDWORD HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\TidaLunar" "EstimatedSize"        $0
  WriteRegDWORD HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\TidaLunar" "NoModify"             1
  WriteRegDWORD HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\TidaLunar" "NoRepair"             1

  WriteUninstaller "$INSTDIR\Uninstall.exe"
SectionEnd

Var RemoveUserData

Function un.onInit
  ; Prompt up front (default No on /S silent uninstalls - preserve user data).
  MessageBox MB_YESNO|MB_ICONQUESTION \
    "Also remove TidaLunar user data (cache, settings, plugins) from %LOCALAPPDATA%\tidalunar?$\n$\nDefault is No (preserve)." \
    /SD IDNO IDYES un_remove_userdata
  StrCpy $RemoveUserData 0
  Return
  un_remove_userdata:
  StrCpy $RemoveUserData 1
FunctionEnd

Section "Uninstall"
  Call un.GetCurrentUserSid                      ; sets $9 = SID, aborts on failure
  !insertmacro AcquireInstallMutex "TidaLunar is running or updating. Close it and click Retry."

  ; Path-scoped kill. taskkill /IM updater.exe would match unrelated apps.
  SetOutPath $PLUGINSDIR
  File "kill-installdir-procs.ps1"
  nsExec::ExecToLog 'powershell.exe -NoProfile -ExecutionPolicy Bypass -WindowStyle Hidden \
    -File "$PLUGINSDIR\kill-installdir-procs.ps1" -InstallDir "$INSTDIR"'
  Call un.WaitForHandleRelease

  RMDir /r "$INSTDIR"

  Delete "$SMPROGRAMS\TidaLunar\TidaLunar.lnk"
  RMDir  "$SMPROGRAMS\TidaLunar"
  Delete "$DESKTOP\TidaLunar.lnk"

  DeleteRegKey HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\TidaLunar"

  ; The app claims tidal:// at runtime and the key outlives the files it points at
  ; unless removal is explicit. But another TIDAL client writes this same HKCU
  ; key, and a command that is not the one we write means the scheme changed hands
  ; since our last launch. The comparison fails toward leaving it: a stale key of
  ; ours costs one click, another app's registration costs it the feature.
  ReadRegStr $0 HKCU "Software\Classes\tidal\shell\open\command" ""
  ${If} $0 == '"$INSTDIR\tidalunar.exe" -- "%1"'
    DeleteRegKey HKCU "Software\Classes\tidal"
  ${EndIf}

  ; Launch at login, written by the app: removed only while it names this install. Must match
  ; run_command in src/platform/autostart/windows.rs.
  ReadRegStr $0 HKCU "Software\Microsoft\Windows\CurrentVersion\Run" "TidaLunar"
  ${If} $0 == '"$INSTDIR\tidalunar.exe"'
    DeleteRegValue HKCU "Software\Microsoft\Windows\CurrentVersion\Run" "TidaLunar"
    DeleteRegValue HKCU "Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run" "TidaLunar"
  ${EndIf}

  ; What Windows keeps of the native plugins' containers, which nothing else removes. Must match
  ; name_for in src/native_runtime/barrier/container.rs.
  FindFirst $R3 $R4 "$LOCALAPPDATA\Packages\tidalunar-native-*"
  ${DoWhile} $R4 != ""
    System::Call 'userenv::DeleteAppContainerProfile(w R4) i .R5'
    ${If} $R5 != 0
      DetailPrint "Could not remove the container $R4 (result: $R5)."
    ${EndIf}
    FindNext $R3 $R4
  ${Loop}
  FindClose $R3

  ${If} $RemoveUserData == 1
    RMDir /r "$LOCALAPPDATA\tidalunar"
  ${EndIf}
SectionEnd
