/**
 * Update Service
 *
 * Checks for updates with the Tauri updater plugin, downloads them in the
 * background, and installs only when asked. A meeting recorder must never
 * restart on its own, so installing is always the user's click.
 */

import { check, Update } from '@tauri-apps/plugin-updater';
import { relaunch } from '@tauri-apps/plugin-process';
import { getVersion } from '@tauri-apps/api/app';

export interface UpdateInfo {
  available: boolean;
  currentVersion: string;
  version?: string;
  date?: string;
  body?: string;
  /** Set by the release (`urgent` in update.json): shown even when snoozed or skipped. */
  urgent?: boolean;
}

export interface UpdateProgress {
  downloaded: number;
  total: number;
  percentage: number;
}

const SNOOZE_MS = 24 * 60 * 60 * 1000;
const SKIPPED_KEY = 'update.skippedVersion';
const SNOOZED_KEY = 'update.snoozed'; // JSON { version, until }
const NOTIFIED_KEY = 'update.notifiedVersion';

export class UpdateService {
  private pending: Update | null = null;
  private checking: Promise<UpdateInfo> | null = null;
  private downloading: Promise<void> | null = null;
  private downloadingFor: Update | null = null;
  private downloadedFor: Update | null = null;
  private progress: UpdateProgress | null = null;
  private progressListeners = new Set<(p: UpdateProgress) => void>();

  /** Concurrent callers share one check. */
  checkForUpdates(): Promise<UpdateInfo> {
    if (!this.checking) {
      this.checking = this.runCheck().finally(() => {
        this.checking = null;
      });
    }
    return this.checking;
  }

  private async runCheck(): Promise<UpdateInfo> {
    const currentVersion = await getVersion();
    const update = await check();
    if (!update) {
      return { available: false, currentVersion };
    }
    // A newer release replaces one already downloaded.
    if (this.pending && this.pending.version !== update.version) {
      await this.pending.close().catch((e) => console.error('Failed to release the old update:', e));
      this.progress = null;
    }
    if (!this.pending || this.pending.version !== update.version) {
      this.pending = update;
    }
    return {
      available: true,
      currentVersion,
      version: update.version,
      date: update.date,
      body: update.body,
      urgent: update.rawJson?.urgent === true,
    };
  }

  isDownloaded(): boolean {
    return this.pending !== null && this.downloadedFor === this.pending;
  }

  currentProgress(): UpdateProgress | null {
    return this.progress;
  }

  onProgress(listener: (p: UpdateProgress) => void): () => void {
    this.progressListeners.add(listener);
    return () => this.progressListeners.delete(listener);
  }

  /** Downloads the pending update once; later calls wait on the same download. */
  download(): Promise<void> {
    const update = this.pending;
    if (!update) {
      return Promise.reject(new Error('No update to download'));
    }
    if (this.downloadedFor === update) {
      return Promise.resolve();
    }
    if (!this.downloading || this.downloadingFor !== update) {
      let total = 0;
      let done = 0;
      const report = (p: UpdateProgress) => {
        if (this.pending !== update) return;
        this.progress = p;
        this.progressListeners.forEach((l) => l(p));
      };
      this.downloadingFor = update;
      const downloading: Promise<void> = update
        .download((event) => {
          switch (event.event) {
            case 'Started':
              total = event.data.contentLength ?? 0;
              report({ downloaded: 0, total, percentage: 0 });
              break;
            case 'Progress':
              done += event.data.chunkLength;
              report({ downloaded: done, total, percentage: total > 0 ? Math.round((done / total) * 100) : 0 });
              break;
            case 'Finished':
              report({ downloaded: total, total, percentage: 100 });
              break;
          }
        })
        .then(() => {
          this.downloadedFor = update;
        })
        .catch((e) => {
          if (this.downloading === downloading) {
            this.downloading = null;
            this.downloadingFor = null;
            this.progress = null;
          }
          throw e;
        });
      this.downloading = downloading;
    }
    return this.downloading;
  }

  /** Installs the downloaded update and restarts. On Windows the installer closes the app itself. */
  async installAndRelaunch(): Promise<void> {
    if (!this.pending) {
      throw new Error('No update to install');
    }
    await this.download();
    await this.pending.install();
    await relaunch();
  }

  async getCurrentVersion(): Promise<string> {
    return getVersion();
  }

  // Reminders: "Later" holds the toast back for a day, "Skip this version"
  // until a newer one. Both live in localStorage so they survive restarts.

  isSkipped(version: string): boolean {
    return localStorage.getItem(SKIPPED_KEY) === version;
  }

  isSnoozed(version: string): boolean {
    try {
      const snoozed = JSON.parse(localStorage.getItem(SNOOZED_KEY) ?? 'null') as { version: string; until: number } | null;
      return snoozed?.version === version && snoozed.until > Date.now();
    } catch {
      return false;
    }
  }

  snooze(version: string): void {
    localStorage.setItem(SNOOZED_KEY, JSON.stringify({ version, until: Date.now() + SNOOZE_MS }));
  }

  skip(version: string): void {
    localStorage.setItem(SKIPPED_KEY, version);
  }

  /** True the first time it is asked for a version, so each one gets one system notification. */
  claimNotification(version: string): boolean {
    if (localStorage.getItem(NOTIFIED_KEY) === version) {
      return false;
    }
    localStorage.setItem(NOTIFIED_KEY, version);
    return true;
  }
}

export const updateService = new UpdateService();
