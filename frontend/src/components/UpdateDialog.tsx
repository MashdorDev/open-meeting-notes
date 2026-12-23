import React, { useState, useEffect, useRef } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { AlertCircle, Loader2 } from 'lucide-react';
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
} from './ui/dialog';
import { Button } from './ui/button';
import { leaveMeeting } from '@/lib/leave-meeting';
import { updateService, UpdateInfo, UpdateProgress } from '@/services/updateService';
import { toast } from 'sonner';

interface UpdateDialogProps {
  open: boolean;
  onOpenChange: (open: boolean) => void;
  updateInfo: UpdateInfo | null;
  /** Recording or saving a meeting: installing restarts the app, which would lose it. */
  isRecording: boolean;
  onDownloaded?: () => void;
  onSkip?: () => void;
}

export function UpdateDialog({ open, onOpenChange, updateInfo, isRecording, onDownloaded, onSkip }: UpdateDialogProps) {
  const [busy, setBusy] = useState(false);
  const [progress, setProgress] = useState<UpdateProgress | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [ready, setReady] = useState(false);
  const recordingRef = useRef(isRecording);
  recordingRef.current = isRecording;

  useEffect(() => {
    if (!open) return;
    setError(null);
    setReady(updateService.isDownloaded());
    setProgress(updateService.currentProgress());
    return updateService.onProgress(setProgress);
  }, [open, updateInfo]);

  // The context lags the backend by up to one poll, so ask both.
  const recordingNow = async () =>
    recordingRef.current || (await invoke<boolean>('is_recording').catch(() => false));

  const showFailure = (err: unknown) => {
    const message = err instanceof Error ? err.message : String(err);
    console.error('Update failed:', err);
    setError(`Update failed: ${message}`);
    toast.error('Update failed', { description: message });
    setBusy(false);
  };

  // On Windows the installer ends the process without the app's own quit.
  const install = async () => {
    try {
      // A recording can start during a long download (tray, call detection).
      if (await recordingNow()) {
        const message = 'A recording started. The update installs after it is saved.';
        setError(message);
        toast.info(message);
        setBusy(false);
        return;
      }
      await updateService.installAndRelaunch();
    } catch (err: unknown) {
      showFailure(err);
    }
  };

  const handleInstall = async () => {
    setError(null);
    if (await recordingNow()) {
      setError('Stop the recording first. Installing restarts the app.');
      return;
    }
    setBusy(true);
    try {
      if (!updateService.isDownloaded()) {
        // A check from About or the tray finds the update without downloading it.
        if (!updateInfo?.version) throw new Error('No update to install');
        await updateService.checkForUpdates();
        await updateService.download();
        setReady(true);
        onDownloaded?.();
      }
      const left = await leaveMeeting(() => void install(), {
        title: 'The update was not installed: your summary edit could not be saved',
        action: 'Install without saving',
      });
      if (!left) {
        // The open dialog blocks clicks on the notice.
        setBusy(false);
        onOpenChange(false);
      }
    } catch (err: unknown) {
      showFailure(err);
    }
  };

  const handleLater = () => {
    if (updateInfo?.version) updateService.snooze(updateInfo.version);
    onOpenChange(false);
  };

  const handleSkip = () => {
    if (updateInfo?.version) updateService.skip(updateInfo.version);
    onSkip?.();
    onOpenChange(false);
  };

  // Closing mid-install would leave nothing to show the failure on.
  const handleOpenChange = (next: boolean) => {
    if (!next && busy) return;
    onOpenChange(next);
  };

  if (!updateInfo?.available) {
    return null;
  }

  const downloading = progress !== null && progress.percentage < 100 && !ready;

  return (
    <Dialog open={open} onOpenChange={handleOpenChange}>
      <DialogContent
        className="sm:max-w-[500px]"
        onEscapeKeyDown={(e) => busy && e.preventDefault()}
        onInteractOutside={(e) => busy && e.preventDefault()}
      >
        <DialogHeader>
          <DialogTitle>Version {updateInfo.version}{updateInfo.urgent ? ' (important fix)' : ''}</DialogTitle>
          <DialogDescription>
            You have {updateInfo.currentVersion}.
            {ready ? ' The update is downloaded and installs when the app restarts.' : ''}
          </DialogDescription>
        </DialogHeader>

        <div className="space-y-4 py-2">
          {updateInfo.body && (
            <div className="bg-gray-50 rounded-lg p-3 max-h-48 overflow-y-auto">
              <p className="text-sm text-gray-700 whitespace-pre-wrap">{updateInfo.body}</p>
            </div>
          )}

          {downloading && progress && (
            <div className="space-y-1">
              <div className="w-full bg-gray-200 rounded-full h-2">
                <div
                  className="bg-blue-600 h-2 rounded-full transition-all duration-300 ease-out"
                  style={{ width: `${Math.min(progress.percentage, 100)}%` }}
                />
              </div>
              <p className="text-xs text-gray-600">
                Downloading {progress.percentage}%
                {progress.total > 0 && ` of ${formatBytes(progress.total)}`}
              </p>
            </div>
          )}

          {isRecording && !error && (
            <p className="text-sm text-gray-600">Installing restarts the app, so it waits until the recording stops.</p>
          )}

          {error && (
            <div className="flex gap-2 bg-red-50 border border-red-200 rounded-lg p-3">
              <AlertCircle className="h-4 w-4 text-red-600 shrink-0 mt-0.5" />
              <p className="text-sm text-red-800">{error}</p>
            </div>
          )}
        </div>

        <DialogFooter className="gap-2 sm:justify-between">
          {!updateInfo.urgent ? (
            <Button variant="ghost" onClick={handleSkip} disabled={busy}>
              Skip this version
            </Button>
          ) : (
            <span />
          )}
          <div className="flex gap-2">
            <Button variant="outline" onClick={handleLater} disabled={busy}>
              Later
            </Button>
            <Button onClick={handleInstall} disabled={busy || isRecording} className="bg-blue-600 hover:bg-blue-700">
              {busy && <Loader2 className="h-4 w-4 mr-2 animate-spin" />}
              {ready ? 'Restart to update' : 'Download and install'}
            </Button>
          </div>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  );
}

function formatBytes(bytes: number): string {
  if (bytes === 0) return '0 Bytes';
  const k = 1024;
  const sizes = ['Bytes', 'KB', 'MB', 'GB'];
  const i = Math.floor(Math.log(bytes) / Math.log(k));
  return Math.round(bytes / Math.pow(k, i) * 100) / 100 + ' ' + sizes[i];
}
