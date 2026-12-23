// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0

package provider

import (
	"context"
	"io"
	"net/http"
	"net/http/httptest"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/hashicorp/terraform-plugin-framework/attr"
	"github.com/hashicorp/terraform-plugin-framework/datasource"
	"github.com/hashicorp/terraform-plugin-framework/providerserver"
	"github.com/hashicorp/terraform-plugin-framework/resource"
	rschema "github.com/hashicorp/terraform-plugin-framework/resource/schema"
	"github.com/hashicorp/terraform-plugin-framework/tfsdk"
	"github.com/hashicorp/terraform-plugin-framework/types"
	"github.com/hashicorp/terraform-plugin-go/tfprotov6"
	"github.com/hashicorp/terraform-plugin-go/tftypes"
)

const notFound = `{"error":{"code":"NOT_FOUND","message":"not found"}}`

type reply struct {
	status int
	body   string
}

// fake replays queued replies per "METHOD /path?query"; the last one repeats.
type fake struct {
	mu      sync.Mutex
	replies map[string][]reply
	calls   []string
	bodies  map[string]string
}

func (f *fake) ServeHTTP(w http.ResponseWriter, r *http.Request) {
	f.mu.Lock()
	defer f.mu.Unlock()
	if r.Header.Get("Authorization") != "Bearer tok" {
		w.WriteHeader(http.StatusUnauthorized)
		return
	}
	key := r.Method + " " + strings.TrimPrefix(r.URL.RequestURI(), "/api/atlas/v1")
	body, _ := io.ReadAll(r.Body)
	f.calls = append(f.calls, key)
	f.bodies[key] = string(body)
	q := f.replies[key]
	if len(q) == 0 {
		w.WriteHeader(http.StatusInternalServerError)
		_, _ = io.WriteString(w, `{"error":{"code":"INTERNAL","message":"unexpected `+key+`"}}`)
		return
	}
	if len(q) > 1 {
		f.replies[key] = q[1:]
	}
	w.WriteHeader(q[0].status)
	_, _ = io.WriteString(w, q[0].body)
}

func (f *fake) called(key string) int {
	f.mu.Lock()
	defer f.mu.Unlock()
	n := 0
	for _, c := range f.calls {
		if c == key {
			n++
		}
	}
	return n
}

func newFake(t *testing.T, replies map[string][]reply) (*fake, *providerData) {
	t.Helper()
	f := &fake{replies: replies, bodies: map[string]string{}}
	srv := httptest.NewServer(f)
	t.Cleanup(srv.Close)
	d, err := newProviderData(srv.URL, "tok", "", "5s", "test")
	if err != nil {
		t.Fatal(err)
	}
	d.poll = time.Millisecond
	return f, d
}

func configured(t *testing.T, r resource.Resource, d *providerData) (resource.Resource, rschema.Schema) {
	t.Helper()
	var cr resource.ConfigureResponse
	r.(resource.ResourceWithConfigure).Configure(context.Background(), resource.ConfigureRequest{ProviderData: d}, &cr)
	var sr resource.SchemaResponse
	r.Schema(context.Background(), resource.SchemaRequest{}, &sr)
	return r, sr.Schema
}

func emptyState(s rschema.Schema) tfsdk.State {
	return tfsdk.State{Schema: s, Raw: tftypes.NewValue(s.Type().TerraformType(context.Background()), nil)}
}

func stateOf(t *testing.T, s rschema.Schema, model any) tfsdk.State {
	t.Helper()
	st := emptyState(s)
	if d := st.Set(context.Background(), model); d.HasError() {
		t.Fatal(d)
	}
	return st
}

func planOf(t *testing.T, s rschema.Schema, model any) tfsdk.Plan {
	t.Helper()
	st := stateOf(t, s, model)
	return tfsdk.Plan{Schema: s, Raw: st.Raw}
}

func plannedVolume(size int64) volumeModel {
	u := types.StringUnknown()
	return volumeModel{
		ID: u, TenantID: types.StringValue("acme"), Name: types.StringValue("web"),
		SizeBytes: types.Int64Value(size), Kind: u, Policy: types.StringNull(),
		BackendID: types.StringNull(), Namespace: u, StorageClass: u,
		AccessMode: types.StringNull(), VolumeMode: types.StringNull(),
		Owner: types.ObjectNull(map[string]attr.Type{
			"product": types.StringType, "resource_type": types.StringType,
			"resource_id": types.StringType, "role": types.StringType,
		}),
		ForceDestroy: types.BoolNull(), State: u, BackendNativeID: u, PVCName: u, PoolID: u,
	}
}

func existingVolume(size int64) volumeModel {
	m := plannedVolume(size).pending("vol_1")
	m.Kind = types.StringValue("block")
	return m
}

const volumeJSON = `{"id":"vol_1","name":"csi-vol-abc","kind":"block","size_bytes":2097152,"state":"bound",
"kubernetes_namespace":"default","pvc_name":"web","storage_class_name":"zyvor-rbd","cluster_id":null,
"pool_id":null,"backend_native_id":"rbd:p/csi-vol-abc","used_bytes":null}`

func job(state string) reply {
	return reply{200, `{"id":"job_1","job_type":"volume.create","state":"` + state + `","error":"boom"}`}
}

var accepted = reply{202, `{"job_id":"job_1","state":"queued","resource":{"volume_id":"vol_1"}}`}

func createVolume(t *testing.T, replies map[string][]reply) (*fake, *resource.CreateResponse) {
	t.Helper()
	f, d := newFake(t, replies)
	r, s := configured(t, NewVolumeResource(), d)
	resp := &resource.CreateResponse{State: emptyState(s)}
	r.Create(context.Background(), resource.CreateRequest{Plan: planOf(t, s, plannedVolume(2<<20))}, resp)
	return f, resp
}

func TestVolumeCreateAwaitsJob(t *testing.T) {
	f, resp := createVolume(t, map[string][]reply{
		"POST /volumes":      {accepted},
		"GET /jobs/job_1":    {job("running"), job("succeeded")},
		"GET /volumes/vol_1": {{200, volumeJSON}},
	})
	if resp.Diagnostics.HasError() {
		t.Fatal(resp.Diagnostics)
	}
	if n := f.called("GET /jobs/job_1"); n != 2 {
		t.Fatalf("job polled %d times, want 2", n)
	}
	var m volumeModel
	resp.State.Get(context.Background(), &m)
	if m.Name.ValueString() != "web" || m.State.ValueString() != "bound" {
		t.Fatalf("unexpected state: %+v", m)
	}
}

func TestVolumeCreateFailedJobKeepsID(t *testing.T) {
	_, resp := createVolume(t, map[string][]reply{
		"POST /volumes":   {accepted},
		"GET /jobs/job_1": {job("failed")},
	})
	if !resp.Diagnostics.HasError() {
		t.Fatal("want an error for a failed job")
	}
	var m volumeModel
	resp.State.Get(context.Background(), &m)
	if m.ID.ValueString() != "vol_1" {
		t.Fatalf("id not tracked: %+v", m)
	}
}

func readVolume(t *testing.T, r404 reply) *resource.ReadResponse {
	t.Helper()
	_, d := newFake(t, map[string][]reply{"GET /volumes/vol_1": {r404}})
	r, s := configured(t, NewVolumeResource(), d)
	st := stateOf(t, s, existingVolume(2<<20))
	resp := &resource.ReadResponse{State: st}
	r.Read(context.Background(), resource.ReadRequest{State: st}, resp)
	return resp
}

func TestVolumeDrift(t *testing.T) {
	resp := readVolume(t, reply{404, notFound})
	if resp.Diagnostics.HasError() || !resp.State.Raw.IsNull() {
		t.Fatalf("deleted volume must leave state: %v", resp.Diagnostics)
	}
	// A 404 that Atlas did not produce must not drop the resource.
	resp = readVolume(t, reply{404, "no route"})
	if !resp.Diagnostics.HasError() || resp.State.Raw.IsNull() {
		t.Fatal("a foreign 404 must be an error")
	}
}

func TestVolumeExpand(t *testing.T) {
	f, d := newFake(t, map[string][]reply{
		"POST /volumes/vol_1/expand": {accepted},
		"GET /jobs/job_1":            {job("succeeded")},
		"GET /volumes/vol_1":         {{200, volumeJSON}},
	})
	r, s := configured(t, NewVolumeResource(), d)
	st := stateOf(t, s, existingVolume(1<<20))
	resp := &resource.UpdateResponse{State: st}
	r.Update(context.Background(), resource.UpdateRequest{State: st, Plan: planOf(t, s, existingVolume(2<<20))}, resp)
	if resp.Diagnostics.HasError() {
		t.Fatal(resp.Diagnostics)
	}
	if got := f.bodies["POST /volumes/vol_1/expand"]; got != `{"new_size_bytes":2097152}` {
		t.Fatalf("expand body %s", got)
	}
}

func TestVolumeShrinkRefused(t *testing.T) {
	_, d := newFake(t, nil)
	r, s := configured(t, NewVolumeResource(), d)
	plan := planOf(t, s, existingVolume(1<<20))
	resp := &resource.ModifyPlanResponse{Plan: plan}
	r.(resource.ResourceWithModifyPlan).ModifyPlan(context.Background(),
		resource.ModifyPlanRequest{State: stateOf(t, s, existingVolume(2<<20)), Plan: plan}, resp)
	if !resp.Diagnostics.HasError() {
		t.Fatal("shrink must be refused")
	}
}

func TestVolumeForceDestroyConfirms(t *testing.T) {
	f, d := newFake(t, map[string][]reply{
		"DELETE /volumes/vol_1?confirm=true": {accepted},
		"GET /jobs/job_1":                    {job("succeeded")},
	})
	r, s := configured(t, NewVolumeResource(), d)
	m := existingVolume(2 << 20)
	m.ForceDestroy = types.BoolValue(true)
	st := stateOf(t, s, m)
	resp := &resource.DeleteResponse{State: st}
	r.Delete(context.Background(), resource.DeleteRequest{State: st}, resp)
	if resp.Diagnostics.HasError() || f.called("GET /jobs/job_1") != 1 {
		t.Fatalf("delete not confirmed or not awaited: %v %v", resp.Diagnostics, f.calls)
	}
}

func TestSnapshotDrift(t *testing.T) {
	_, d := newFake(t, map[string][]reply{"GET /snapshots": {{200, `[]`}}})
	r, s := configured(t, NewSnapshotResource(), d)
	n := types.StringNull()
	st := stateOf(t, s, snapshotModel{ID: types.StringValue("snap_1"), VolumeID: types.StringValue("vol_1"),
		Name: n, SnapshotClass: n, ForceDestroy: types.BoolNull(), TenantID: n, State: n, Consistency: n, CreatedAt: n})
	resp := &resource.ReadResponse{State: st}
	r.Read(context.Background(), resource.ReadRequest{State: st}, resp)
	if resp.Diagnostics.HasError() || !resp.State.Raw.IsNull() {
		t.Fatalf("missing snapshot must leave state: %v", resp.Diagnostics)
	}
}

func TestBucketCreate(t *testing.T) {
	f, d := newFake(t, map[string][]reply{
		"POST /buckets":   {{202, `{"job_id":"job_1","state":"queued","resource":{"bucket_id":"bkt_1"}}`}},
		"GET /jobs/job_1": {job("succeeded")},
		"GET /buckets/bkt_1": {{200, `{"id":"bkt_1","tenant_id":"global","name":"backups",
			"backend_id":"bkd_ceph_lab","namespace":"rook-ceph","state":"bound"}`}},
	})
	r, s := configured(t, NewBucketResource(), d)
	u, n := types.StringUnknown(), types.StringNull()
	plan := bucketModel{ID: u, Name: types.StringValue("backups"), BackendID: u, Namespace: u, StorageClass: n,
		MaxObjects: types.Int64Null(), MaxSize: types.StringValue("2G"), ObjectLock: types.BoolNull(),
		ForceDestroy: types.BoolNull(), TenantID: u, BucketName: u, Endpoint: u, Region: u, SecretRef: u, State: u}
	resp := &resource.CreateResponse{State: emptyState(s)}
	r.Create(context.Background(), resource.CreateRequest{Plan: planOf(t, s, plan)}, resp)
	if resp.Diagnostics.HasError() {
		t.Fatal(resp.Diagnostics)
	}
	if got := f.bodies["POST /buckets"]; got != `{"name":"backups","max_size":"2G"}` {
		t.Fatalf("create body %s", got)
	}
}

func TestScheduleCreateAndDrift(t *testing.T) {
	const sched = `{"id":"sched_1","tenant_id":"acme","volume_id":"vol_1","kind":"snapshot","bucket_id":null,
"mode":"manifest","interval_secs":3600,"keep":0,"enabled":true,"next_run_at":"2026-01-01T00:00:00Z"}`
	_, d := newFake(t, map[string][]reply{
		"POST /volumes/vol_1/schedule":   {{201, sched}},
		"GET /schedules?volume_id=vol_1": {{200, `[]`}},
	})
	r, s := configured(t, NewScheduleResource(), d)
	u := types.StringUnknown()
	plan := scheduleModel{ID: u, VolumeID: types.StringValue("vol_1"), IntervalSecs: types.Int64Value(3600),
		Keep: types.Int64Value(0), Kind: types.StringValue("snapshot"), BucketID: types.StringNull(),
		Mode: u, TenantID: u, Enabled: types.BoolUnknown()}
	created := &resource.CreateResponse{State: emptyState(s)}
	r.Create(context.Background(), resource.CreateRequest{Plan: planOf(t, s, plan)}, created)
	if created.Diagnostics.HasError() {
		t.Fatal(created.Diagnostics)
	}
	read := &resource.ReadResponse{State: created.State}
	r.Read(context.Background(), resource.ReadRequest{State: created.State}, read)
	if read.Diagnostics.HasError() || !read.State.Raw.IsNull() {
		t.Fatalf("missing schedule must leave state: %v", read.Diagnostics)
	}
}

func TestPoolsRead(t *testing.T) {
	_, d := newFake(t, map[string][]reply{"GET /pools?kind=rbd": {{200,
		`[{"id":"pool_1","cluster_id":"c1","name":"rbd","kind":"rbd","health":"ok","replica_size":3}]`}}})
	ds := NewPoolsDataSource()
	ctx := context.Background()
	var cr datasource.ConfigureResponse
	ds.(datasource.DataSourceWithConfigure).Configure(ctx, datasource.ConfigureRequest{ProviderData: d}, &cr)
	var sr datasource.SchemaResponse
	ds.Schema(ctx, datasource.SchemaRequest{}, &sr)
	st := tfsdk.State{Schema: sr.Schema, Raw: tftypes.NewValue(sr.Schema.Type().TerraformType(ctx), nil)}
	if diags := st.Set(ctx, &poolsModel{Backend: types.StringNull(), Kind: types.StringValue("rbd")}); diags.HasError() {
		t.Fatal(diags)
	}
	resp := &datasource.ReadResponse{State: st}
	ds.Read(ctx, datasource.ReadRequest{Config: tfsdk.Config{Schema: sr.Schema, Raw: st.Raw}}, resp)
	var m poolsModel
	resp.State.Get(ctx, &m)
	if resp.Diagnostics.HasError() || len(m.Pools) != 1 || m.Pools[0].ReplicaSize.ValueInt64() != 3 {
		t.Fatalf("pools %+v %v", m.Pools, resp.Diagnostics)
	}
}

// The framework validates every schema when it serves them.
func TestSchemasAndSensitiveToken(t *testing.T) {
	server, err := providerserver.NewProtocol6WithError(New("test")())()
	if err != nil {
		t.Fatal(err)
	}
	resp, err := server.GetProviderSchema(context.Background(), &tfprotov6.GetProviderSchemaRequest{})
	if err != nil {
		t.Fatal(err)
	}
	for _, d := range resp.Diagnostics {
		t.Error(d.Summary, d.Detail)
	}
	if len(resp.ResourceSchemas) != 4 || len(resp.DataSourceSchemas) != 1 {
		t.Fatalf("got %d resources, %d data sources", len(resp.ResourceSchemas), len(resp.DataSourceSchemas))
	}
	for _, a := range resp.Provider.Block.Attributes {
		if a.Name == "token" && !a.Sensitive {
			t.Fatal("token must be sensitive")
		}
	}
}
