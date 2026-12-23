// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0

package atlas

import (
	"context"
	"net/http"
	"net/url"
)

// Pool is a StoragePool.
type Pool struct {
	ID          string  `json:"id"`
	ClusterID   string  `json:"cluster_id"`
	Name        string  `json:"name"`
	Kind        string  `json:"kind"`
	DeviceClass *string `json:"device_class"`
	ReplicaSize *int64  `json:"replica_size"`
	UsedBytes   *int64  `json:"used_bytes"`
	MaxBytes    *int64  `json:"max_bytes"`
	Health      string  `json:"health"`
}

// PoolFilter narrows GET /pools. Empty fields are not sent.
type PoolFilter struct {
	Backend string
	Kind    string
}

// Bucket is a StorageBucket. S3 keys are never returned; SecretRef names the
// Kubernetes Secret that holds them.
type Bucket struct {
	ID         string  `json:"id"`
	TenantID   string  `json:"tenant_id"`
	Name       string  `json:"name"`
	BackendID  *string `json:"backend_id"`
	BucketName *string `json:"bucket_name"`
	Endpoint   *string `json:"endpoint"`
	Region     *string `json:"region"`
	SecretRef  *string `json:"secret_ref"`
	Namespace  *string `json:"namespace"`
	State      string  `json:"state"`
	CreatedAt  *string `json:"created_at"`
}

// CreateBucketRequest is the body of POST /buckets. The bucket's tenant comes
// from the token, not the request.
type CreateBucketRequest struct {
	Name         string `json:"name"`
	BackendID    string `json:"backend_id,omitempty"`
	Namespace    string `json:"namespace,omitempty"`
	StorageClass string `json:"storage_class,omitempty"`
	MaxObjects   *int64 `json:"max_objects,omitempty"`
	MaxSize      string `json:"max_size,omitempty"`
	ObjectLock   bool   `json:"object_lock,omitempty"`
}

// Schedule is a SnapshotSchedule.
type Schedule struct {
	ID           string  `json:"id"`
	TenantID     string  `json:"tenant_id"`
	VolumeID     string  `json:"volume_id"`
	Kind         string  `json:"kind"`
	BucketID     *string `json:"bucket_id"`
	Mode         string  `json:"mode"`
	IntervalSecs int64   `json:"interval_secs"`
	Keep         int64   `json:"keep"`
	Enabled      bool    `json:"enabled"`
	LastRunAt    *string `json:"last_run_at"`
	NextRunAt    string  `json:"next_run_at"`
	CreatedAt    *string `json:"created_at"`
}

// ScheduleRequest is the body of POST /volumes/{id}/schedule.
type ScheduleRequest struct {
	IntervalSecs int64  `json:"interval_secs"`
	Keep         int64  `json:"keep"`
	Kind         string `json:"kind,omitempty"`
	BucketID     string `json:"bucket_id,omitempty"`
	Mode         string `json:"mode,omitempty"`
}

// DeleteVolumeConfirmed calls DELETE /volumes/{id}?confirm=true, which the
// gateway requires for production and database class volumes.
func (c *Client) DeleteVolumeConfirmed(ctx context.Context, id string) (Accepted, error) {
	return c.write(ctx, http.MethodDelete, APIPrefix+"/volumes/"+esc(id), url.Values{"confirm": {"true"}}, nil)
}

// ListPools calls GET /pools.
func (c *Client) ListPools(ctx context.Context, f PoolFilter) ([]Pool, error) {
	q := url.Values{}
	if f.Backend != "" {
		q.Set("backend", f.Backend)
	}
	if f.Kind != "" {
		q.Set("kind", f.Kind)
	}
	var out []Pool
	_, err := c.do(ctx, http.MethodGet, APIPrefix+"/pools", q, nil, &out)
	return out, err
}

// CreateBucket calls POST /buckets. Resource.BucketID is set on success.
func (c *Client) CreateBucket(ctx context.Context, r CreateBucketRequest) (Accepted, error) {
	return c.write(ctx, http.MethodPost, APIPrefix+"/buckets", nil, r)
}

// GetBucket calls GET /buckets/{id}.
func (c *Client) GetBucket(ctx context.Context, id string) (Bucket, error) {
	var b Bucket
	_, err := c.do(ctx, http.MethodGet, APIPrefix+"/buckets/"+esc(id), nil, nil, &b)
	return b, err
}

// DeleteBucket calls DELETE /buckets/{id}. Without force, a bucket that backups
// reference is refused with a 409.
func (c *Client) DeleteBucket(ctx context.Context, id string, force bool) (Accepted, error) {
	var q url.Values
	if force {
		q = url.Values{"force": {"true"}}
	}
	return c.write(ctx, http.MethodDelete, APIPrefix+"/buckets/"+esc(id), q, nil)
}

// CreateSchedule calls POST /volumes/{id}/schedule. It completes synchronously.
func (c *Client) CreateSchedule(ctx context.Context, volumeID string, r ScheduleRequest) (Schedule, error) {
	var s Schedule
	_, err := c.do(ctx, http.MethodPost, APIPrefix+"/volumes/"+esc(volumeID)+"/schedule", nil, r, &s)
	return s, err
}

// ListSchedules calls GET /schedules, scoped to one volume when volumeID is non-empty.
func (c *Client) ListSchedules(ctx context.Context, volumeID string) ([]Schedule, error) {
	var q url.Values
	if volumeID != "" {
		q = url.Values{"volume_id": {volumeID}}
	}
	var out []Schedule
	_, err := c.do(ctx, http.MethodGet, APIPrefix+"/schedules", q, nil, &out)
	return out, err
}

// DeleteSchedule calls DELETE /schedules/{id}. It completes synchronously.
func (c *Client) DeleteSchedule(ctx context.Context, id string) error {
	_, err := c.do(ctx, http.MethodDelete, APIPrefix+"/schedules/"+esc(id), nil, nil, nil)
	return err
}
