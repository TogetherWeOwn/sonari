export type JobQuality = 27 | 7 | 6 | 5
export type JobStatus = 'queued' | 'running' | 'done' | 'partial' | 'failed' | 'cancelled'
export type JobKind = 'track' | 'album' | 'playlist'
export type JobPriority = 'normal' | 'live'
type TaskStatus = 'queued' | 'running' | 'done' | 'failed'

interface JobOptions {
  id: string | number
  quality?: JobQuality | `${JobQuality}` | null
  callback_url?: string | null
  max_retries?: 0 | 1 | 2 | 3 | 4 | 5 | 6
}

export type CreateJobRequest = JobOptions & (
  | { type: 'album'; track_ids?: readonly (string | number)[]; priority?: 'normal' | null }
  | { type: 'playlist'; track_ids?: never; priority?: 'normal' | null }
  | { type: 'track'; track_ids?: never; priority?: JobPriority | null }
)

interface JobTask {
  status: TaskStatus
  file: string | null
  error: string | null
}

export interface Job {
  id: string
  type: JobKind
  catalog_id: string
  quality: JobQuality
  priority: JobPriority
  status: JobStatus
  /** True for a track_ids selection from an incomplete or inconsistent album listing. */
  album_incomplete?: boolean
  created_at_ms: number
  finished_at_ms: number | null
  title: string | null
  upc: string | null
  /** Present on GET /v1/jobs/{id}. `tracks_ahead` counts tracks of earlier open jobs the transfer queue serves first; 0 once a track of this job is running. */
  queue?: { tracks_ahead: number }
  /** Job-wide stop code, a shared track error code, or tracks_failed for individual track errors. */
  failure_reason: string | null
  progress: {
    tracks_total: number
    tracks_done: number
    tracks_running: number
    tracks_failed: number
    files: number
    bytes: number
  }
  tracks: (JobTask & {
    track_id: string
    disc_number: number
    track_number: number
    title: string | null
    isrc: string | null
    /** Null for failed tracks. `bytes_done` advances one 6 MiB part at a time; `bytes_total` is null until the first part is recorded. */
    stage: 'queued' | 'downloading' | 'tagging' | 'copying' | 'done' | null
    bytes_done: number | null
    bytes_total: number | null
    attempts: number
    retry_count: number
    last_error_code: string | null
    restriction: string | null
    bytes: number | null
    format_id: number | null
  })[]
  assets: (JobTask & { kind: 'cover' | 'booklet' })[]
  callback: {
    status: 'none' | 'pending' | 'delivered' | 'failed' | 'dead_lettered'
    attempts: number
    last_status: number | null
    next_retry_at: number | null
  } | null
}

export interface JobFiles {
  job: string
  status: JobStatus
  expires_at: number
  files: { name: string; bytes: number; content_type: string; url: string }[]
}

export type JobApiError<Code extends string = string> = {
  error: { code: Code; message: string; retryable: boolean; request_id: string }
}

export type JobSelectionError = JobApiError<'invalid_track_ids' | 'track_not_in_album'>

export interface JobWriteOperations {
  '/v1/jobs': {
    method: 'POST'
    body: CreateJobRequest
    responses: {
      202: Job
      400: JobApiError
      422: JobApiError<'live_track_only' | 'track_not_in_album' | 'album_has_no_tracks' | 'album_too_large' |
        'playlist_has_no_tracks' | 'playlist_too_large' | 'playlist_track_unavailable' | 'track_unavailable'>
      429: JobApiError<'jobs_in_flight_limit' | 'live_jobs_in_flight_limit' | 'rate_limit_exceeded'>
    }
  }
  '/v1/jobs/{id}/retry': {
    method: 'POST'
    body?: never
    responses: {
      202: Job
      403: JobApiError<'forbidden'>
      404: JobApiError<'not_found'>
      409: JobApiError<'job_not_retryable'>
      429: JobApiError<'jobs_in_flight_limit' | 'live_jobs_in_flight_limit' | 'rate_limit_exceeded'>
    }
  }
}
