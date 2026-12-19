/**
 * Client-Side Request Queue Manager for Contract Simulation Calls.
 *
 * Prevents hitting Soroban RPC rate limits by queuing incoming simulation requests
 * and pacing execution to a configurable rate (default: max 2 requests per second).
 */

export interface RequestQueueOptions {
  /** Maximum number of requests allowed per second. Defaults to 2. */
  maxRequestsPerSecond?: number;
}

export interface PersistedQueueTask {
  type: string;
  payload: unknown;
}

interface QueuedTask<T> {
  task: () => Promise<T>;
  resolve: (value: T | PromiseLike<T>) => void;
  reject: (reason?: any) => void;
  persistedTask?: PersistedQueueTask;
}

export const REQUEST_QUEUE_STORAGE_KEY = 'sky-moon-scope-request-queue';

export class RequestQueueManager {
  private queue: QueuedTask<any>[] = [];
  private maxRequestsPerSecond: number;
  private minIntervalMs: number;
  private lastExecutionTime: number = 0;
  private activeCount: number = 0;
  private timer: ReturnType<typeof setTimeout> | null = null;
  private restoreHandlers = new Map<string, (payload: unknown) => Promise<unknown>>();

  constructor(options: RequestQueueOptions = {}) {
    this.maxRequestsPerSecond = options.maxRequestsPerSecond ?? 2;
    this.minIntervalMs = Math.ceil(1000 / this.maxRequestsPerSecond);
  }

  /**
   * Enqueues an async task (e.g. RPC contract simulation call) to be executed within the rate limit.
   */
  public enqueue<T>(task: () => Promise<T>, persistedTask?: PersistedQueueTask): Promise<T> {
    return new Promise<T>((resolve, reject) => {
      this.queue.push({ task, resolve, reject, persistedTask });
      this.persistPendingQueue();
      this.processQueue();
    });
  }

  public registerRestoreHandler<T>(
    type: string,
    handler: (payload: unknown) => Promise<T>,
  ): void {
    this.restoreHandlers.set(type, handler);
  }

  /**
   * Re-enqueues serializable work left pending by the previous page instance.
   */
  public restorePending(): number {
    const storage = this.getSessionStorage();
    if (!storage) return 0;

    let restoredTasks: PersistedQueueTask[];
    try {
      const raw = storage.getItem(REQUEST_QUEUE_STORAGE_KEY);
      if (!raw) return 0;
      const parsed: unknown = JSON.parse(raw);
      if (!Array.isArray(parsed) || !parsed.every(this.isPersistedQueueTask)) {
        throw new Error('Stored request queue has an invalid format');
      }
      restoredTasks = parsed;
    } catch (error) {
      console.error('Unable to restore the pending request queue:', error);
      try {
        storage.removeItem(REQUEST_QUEUE_STORAGE_KEY);
      } catch (storageError) {
        console.error('Unable to clear the invalid pending request queue:', storageError);
      }
      return 0;
    }

    if (restoredTasks.some(({ type }) => !this.restoreHandlers.has(type))) {
      console.error('Unable to restore the pending request queue: a task handler is unavailable');
      return 0;
    }

    try {
      storage.removeItem(REQUEST_QUEUE_STORAGE_KEY);
    } catch (error) {
      console.error('Unable to claim the pending request queue for restoration:', error);
      return 0;
    }
    for (const persistedTask of restoredTasks) {
      const handler = this.restoreHandlers.get(persistedTask.type);
      if (!handler) continue;
      this.enqueue(() => handler(persistedTask.payload), persistedTask).catch((error) => {
        console.error(`Restored request queue task "${persistedTask.type}" failed:`, error);
      });
    }
    return restoredTasks.length;
  }

  /**
   * Returns the current number of tasks waiting in the queue.
   */
  public getQueueLength(): number {
    return this.queue.length;
  }

  /**
   * Returns true if there are tasks currently executing or waiting in the queue.
   */
  public isProcessing(): boolean {
    return this.activeCount > 0 || this.queue.length > 0;
  }

  /**
   * Clears all pending tasks in the queue and rejects them with an error.
   */
  public clear(): void {
    if (this.timer !== null) {
      clearTimeout(this.timer);
      this.timer = null;
    }
    const cancelled = [...this.queue];
    this.queue = [];
    this.persistPendingQueue();
    for (const item of cancelled) {
      item.reject(new Error('Request queue cleared'));
    }
  }

  private processQueue(): void {
    if (this.queue.length === 0 || this.timer !== null) {
      return;
    }

    const now = Date.now();
    const timeSinceLast = now - this.lastExecutionTime;
    const waitTime = Math.max(0, this.minIntervalMs - timeSinceLast);

    if (waitTime > 0) {
      this.timer = setTimeout(() => {
        this.timer = null;
        this.executeNext();
      }, waitTime);
    } else {
      this.executeNext();
    }
  }

  private executeNext(): void {
    if (this.queue.length === 0) {
      return;
    }

    const nextItem = this.queue.shift();
    if (!nextItem) return;
    this.persistPendingQueue();

    this.activeCount++;
    this.lastExecutionTime = Date.now();

    try {
      const promise = nextItem.task();
      Promise.resolve(promise)
        .then(nextItem.resolve)
        .catch(nextItem.reject)
        .finally(() => {
          this.activeCount = Math.max(0, this.activeCount - 1);
          this.processQueue();
        });
    } catch (err) {
      nextItem.reject(err);
      this.activeCount = Math.max(0, this.activeCount - 1);
      this.processQueue();
    }
  }

  private isPersistedQueueTask(value: unknown): value is PersistedQueueTask {
    return (
      typeof value === 'object' &&
      value !== null &&
      'type' in value &&
      typeof value.type === 'string' &&
      'payload' in value
    );
  }

  private getSessionStorage(): Storage | null {
    if (typeof window === 'undefined') return null;
    try {
      return window.sessionStorage;
    } catch (error) {
      console.warn('Session storage is unavailable; pending requests cannot be restored:', error);
      return null;
    }
  }

  private persistPendingQueue(): void {
    const storage = this.getSessionStorage();
    if (!storage) return;
    const persistedTasks = this.queue.flatMap((item) =>
      item.persistedTask ? [item.persistedTask] : [],
    );

    try {
      if (persistedTasks.length === 0) {
        storage.removeItem(REQUEST_QUEUE_STORAGE_KEY);
      } else {
        storage.setItem(REQUEST_QUEUE_STORAGE_KEY, JSON.stringify(persistedTasks));
      }
    } catch (error) {
      console.warn('Unable to persist pending requests for this session:', error);
    }
  }
}

/**
 * Singleton instance of Simulation Queue Manager configured for 2 requests per second limit.
 */
export const simulationQueueManager = new RequestQueueManager({ maxRequestsPerSecond: 2 });

/**
 * Higher-order function to wrap an async call with the rate-limiting simulation queue manager.
 */
export function wrapWithRateLimit<TArgs extends any[], TRet>(
  fn: (...args: TArgs) => Promise<TRet>,
  queueManager: RequestQueueManager = simulationQueueManager,
): (...args: TArgs) => Promise<TRet> {
  return (...args: TArgs) => queueManager.enqueue(() => fn(...args));
}
