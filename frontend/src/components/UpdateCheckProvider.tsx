'use client'

import React, { createContext, useContext, useState, useCallback, useEffect, useRef } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { getCurrentWindow } from '@tauri-apps/api/window';
import { updateService, UpdateInfo } from '@/services/updateService';
import { useRecordingState, RecordingStatus } from '@/contexts/RecordingStateContext';
import { toast } from 'sonner';
import { UpdateDialog } from './UpdateDialog';
import { showUpdateNotification } from './UpdateNotification';

// The app lives in the tray for days, so a check at launch alone misses
// releases until the next restart.
const CHECK_EVERY_MS = 6 * 60 * 60 * 1000;
const FIRST_CHECK_DELAY_MS = 2000;
// Restarting is only safe once a meeting is fully saved: capture stops
// before the transcripts and the meeting row are written.
const SAFE_TO_RESTART = new Set([RecordingStatus.IDLE, RecordingStatus.COMPLETED, RecordingStatus.ERROR]);

interface UpdateCheckContextType {
  /** The update to offer, or null when there is none (or it was skipped). */
  updateInfo: UpdateInfo | null;
  /** Downloaded and ready to install with one click. */
  isReady: boolean;
  isChecking: boolean;
  checkForUpdates: () => Promise<UpdateInfo | null>;
  showUpdateDialog: () => void;
}

const UpdateCheckContext = createContext<UpdateCheckContextType | undefined>(undefined);

export function UpdateCheckProvider({ children }: { children: React.ReactNode }) {
  const { isRecording: capturing, status } = useRecordingState();
  const isRecording = capturing || !SAFE_TO_RESTART.has(status);
  const [showDialog, setShowDialog] = useState(false);
  const [updateInfo, setUpdateInfo] = useState<UpdateInfo | null>(null);
  const [isReady, setIsReady] = useState(false);
  const [isChecking, setIsChecking] = useState(false);
  // An urgent update found during a recording opens its dialog afterwards.
  const [urgentWaiting, setUrgentWaiting] = useState(false);
  const recordingRef = useRef(isRecording);
  recordingRef.current = isRecording;

  const handleShowDialog = useCallback(() => setShowDialog(true), []);

  const notifyIfHidden = useCallback(async (info: UpdateInfo) => {
    const version = info.version;
    if (!version || (await getCurrentWindow().isVisible())) return;
    if (!updateService.claimNotification(version)) return;
    try {
      await invoke('show_notification', {
        notification: {
          id: null,
          title: 'Open Meeting Notes update',
          body: updateService.isDownloaded()
            ? `Version ${version} is ready. Open the app to install it.`
            : `Version ${version} is available. Open the app to update.`,
          notification_type: 'UpdateAvailable',
          priority: info.urgent ? 'High' : 'Normal',
          timeout: 'Default',
          icon: null,
          sound: false,
          actions: [],
        },
      });
    } catch (e) {
      console.error('Failed to show the update notification:', e);
    }
  }, []);

  /** A background check: quiet, downloads first, then tells the user once. */
  const backgroundCheck = useCallback(async () => {
    let info: UpdateInfo;
    try {
      info = await updateService.checkForUpdates();
    } catch (e) {
      console.error('Update check failed:', e);
      return;
    }
    const version = info.version;
    if (!info.available || !version) {
      setUpdateInfo(null);
      return;
    }
    if (updateService.isSkipped(version) && !info.urgent) {
      setUpdateInfo(null);
      return;
    }
    setUpdateInfo(info);
    setIsReady(updateService.isDownloaded());
    try {
      await updateService.download();
      setIsReady(true);
    } catch (e) {
      // The dialog downloads on click instead.
      console.error('Background update download failed:', e);
    }

    if (info.urgent) {
      if (recordingRef.current) setUrgentWaiting(true);
      else setShowDialog(true);
    } else if (!updateService.isSnoozed(version) && !recordingRef.current) {
      // Not during a recording: the sidebar entry already says it.
      showUpdateNotification(info, updateService.isDownloaded(), handleShowDialog);
    }
    await notifyIfHidden(info);
  }, [handleShowDialog, notifyIfHidden]);

  useEffect(() => {
    const first = setTimeout(backgroundCheck, FIRST_CHECK_DELAY_MS);
    const every = setInterval(backgroundCheck, CHECK_EVERY_MS);
    return () => {
      clearTimeout(first);
      clearInterval(every);
    };
  }, [backgroundCheck]);

  useEffect(() => {
    if (urgentWaiting && !isRecording) {
      setUrgentWaiting(false);
      setShowDialog(true);
    }
  }, [urgentWaiting, isRecording]);

  /** A check the user asked for: always answers, and shows a skipped version too. */
  const checkForUpdates = useCallback(async () => {
    setIsChecking(true);
    try {
      const info = await updateService.checkForUpdates();
      setUpdateInfo(info.available ? info : null);
      setIsReady(info.available && updateService.isDownloaded());
      return info;
    } catch (e) {
      console.error('Update check failed:', e);
      return null;
    } finally {
      setIsChecking(false);
    }
  }, []);

  useEffect(() => {
    // The dialog renders nothing without an update, so a tray click that
    // finds none needs its own answer.
    const handleTrayCheck = async () => {
      const info = await checkForUpdates();
      if (info?.available) {
        setShowDialog(true);
      } else if (info) {
        toast.success('You are running the latest version');
      } else {
        toast.error('Could not check for updates');
      }
    };

    window.addEventListener('check-updates-from-tray', handleTrayCheck);
    return () => window.removeEventListener('check-updates-from-tray', handleTrayCheck);
  }, [checkForUpdates]);

  return (
    <UpdateCheckContext.Provider
      value={{
        updateInfo,
        isReady,
        isChecking,
        checkForUpdates,
        showUpdateDialog: handleShowDialog,
      }}
    >
      {children}
      <UpdateDialog
        open={showDialog}
        onOpenChange={setShowDialog}
        updateInfo={updateInfo}
        isRecording={isRecording}
        onDownloaded={() => setIsReady(true)}
        onSkip={() => setUpdateInfo(null)}
      />
    </UpdateCheckContext.Provider>
  );
}

export function useUpdateCheckContext() {
  const context = useContext(UpdateCheckContext);
  if (context === undefined) {
    throw new Error('useUpdateCheckContext must be used within UpdateCheckProvider');
  }
  return context;
}
