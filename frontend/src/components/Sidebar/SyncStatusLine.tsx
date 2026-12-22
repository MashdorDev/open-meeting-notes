'use client';

import { useEffect, useState } from 'react';
import { useRouter } from 'next/navigation';
import { leaveMeeting } from '@/lib/leave-meeting';
import { invoke } from '@tauri-apps/api/core';
import { listen } from '@tauri-apps/api/event';

interface SyncStatus {
  last_sync: number | null;
  last_error: string | null;
  running: boolean;
}

function ago(ms: number, now: number): string {
  const minutes = Math.floor((now - ms) / 60_000);
  if (minutes < 1) return 'just now';
  if (minutes < 60) return `${minutes} min ago`;
  const hours = Math.floor(minutes / 60);
  if (hours < 24) return `${hours} h ago`;
  return new Date(ms).toLocaleDateString();
}

/** One line above the version: how the last sync went. Hidden when sync is off. */
export function SyncStatusLine() {
  const router = useRouter();
  const [enabled, setEnabled] = useState(false);
  const [status, setStatus] = useState<SyncStatus | null>(null);
  const [now, setNow] = useState(Date.now());

  useEffect(() => {
    const refresh = () => {
      // Both are plain (main thread) commands, cheap to poll.
      invoke<{ server_url: string }>('get_sync_config')
        .then((c) => setEnabled(!!c.server_url))
        .catch(() => setEnabled(false));
      invoke<SyncStatus>('get_sync_status').then(setStatus).catch(() => setStatus(null));
      setNow(Date.now());
    };
    refresh();
    const timer = setInterval(refresh, 10_000);
    const unlisten = listen('sync-pulled', refresh);
    return () => {
      clearInterval(timer);
      unlisten.then((f) => f());
    };
  }, []);

  if (!enabled || !status) return null;

  const [text, color] = status.running
    ? ['Syncing…', 'text-gray-500']
    : status.last_error
      ? ['Sync failed', 'text-red-600']
      : status.last_sync
        ? [`Synced ${ago(status.last_sync, now)}`, 'text-gray-400']
        : ['Not synced yet', 'text-gray-400'];

  return (
    <button
      onClick={() => void leaveMeeting(() => router.push('/settings'))}
      title={status.last_error ?? 'Sync settings'}
      className={`w-full flex items-center justify-center px-3 pt-1 text-xs hover:underline ${color}`}
    >
      {text}
    </button>
  );
}
