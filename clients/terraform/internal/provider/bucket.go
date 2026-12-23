// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0

package provider

import (
	"context"

	"github.com/hashicorp/terraform-plugin-framework/path"
	"github.com/hashicorp/terraform-plugin-framework/resource"
	"github.com/hashicorp/terraform-plugin-framework/resource/schema"
	"github.com/hashicorp/terraform-plugin-framework/resource/schema/planmodifier"
	"github.com/hashicorp/terraform-plugin-framework/resource/schema/stringplanmodifier"
	"github.com/hashicorp/terraform-plugin-framework/types"

	atlas "github.com/zyvorai/atlas/clients/go"
)

var _ resource.ResourceWithImportState = (*bucketResource)(nil)

type bucketResource struct{ base }

// NewBucketResource returns the atlas_bucket resource.
func NewBucketResource() resource.Resource { return &bucketResource{} }

type bucketModel struct {
	ID           types.String `tfsdk:"id"`
	Name         types.String `tfsdk:"name"`
	BackendID    types.String `tfsdk:"backend_id"`
	Namespace    types.String `tfsdk:"namespace"`
	StorageClass types.String `tfsdk:"storage_class"`
	MaxObjects   types.Int64  `tfsdk:"max_objects"`
	MaxSize      types.String `tfsdk:"max_size"`
	ObjectLock   types.Bool   `tfsdk:"object_lock"`
	ForceDestroy types.Bool   `tfsdk:"force_destroy"`
	TenantID     types.String `tfsdk:"tenant_id"`
	BucketName   types.String `tfsdk:"bucket_name"`
	Endpoint     types.String `tfsdk:"endpoint"`
	Region       types.String `tfsdk:"region"`
	SecretRef    types.String `tfsdk:"secret_ref"`
	State        types.String `tfsdk:"state"`
}

func (r *bucketResource) Metadata(_ context.Context, req resource.MetadataRequest, resp *resource.MetadataResponse) {
	resp.TypeName = req.ProviderTypeName + "_bucket"
}

func (r *bucketResource) Schema(_ context.Context, _ resource.SchemaRequest, resp *resource.SchemaResponse) {
	createOnlyStr := []planmodifier.String{createOnlyString{}}
	optionalComputed := []planmodifier.String{
		stringplanmodifier.UseStateForUnknown(),
		stringplanmodifier.RequiresReplaceIfConfigured(),
	}
	resp.Schema = schema.Schema{
		Description: "An object storage bucket. Atlas cannot change a bucket, so changed arguments replace it.",
		Attributes: map[string]schema.Attribute{
			"id": schema.StringAttribute{Computed: true,
				PlanModifiers: []planmodifier.String{stringplanmodifier.UseStateForUnknown()}},
			"name": schema.StringAttribute{Required: true,
				Description:   "Lowercase RFC 1123 name, at least 3 characters.",
				PlanModifiers: []planmodifier.String{stringplanmodifier.RequiresReplace()}},
			"backend_id":    schema.StringAttribute{Optional: true, Computed: true, PlanModifiers: optionalComputed},
			"namespace":     schema.StringAttribute{Optional: true, Computed: true, PlanModifiers: optionalComputed},
			"storage_class": schema.StringAttribute{Optional: true, PlanModifiers: createOnlyStr},
			"max_objects": schema.Int64Attribute{Optional: true,
				PlanModifiers: []planmodifier.Int64{createOnlyInt64{}}},
			"max_size": schema.StringAttribute{Optional: true, Description: "Quota such as 2G.",
				PlanModifiers: createOnlyStr},
			"object_lock": schema.BoolAttribute{Optional: true,
				PlanModifiers: []planmodifier.Bool{createOnlyBool{}}},
			"force_destroy": schema.BoolAttribute{Optional: true,
				Description: "Delete even if backups reference the bucket. Apply it before destroying."},
			"tenant_id":   schema.StringAttribute{Computed: true},
			"bucket_name": schema.StringAttribute{Computed: true},
			"endpoint":    schema.StringAttribute{Computed: true},
			"region":      schema.StringAttribute{Computed: true},
			"secret_ref": schema.StringAttribute{Computed: true,
				Description: "Kubernetes Secret holding the S3 keys. The keys are never returned."},
			"state": schema.StringAttribute{Computed: true},
		},
	}
}

func (m *bucketModel) apply(b atlas.Bucket) {
	m.ID = types.StringValue(b.ID)
	m.Name = types.StringValue(b.Name)
	m.BackendID = serverOr(b.BackendID, m.BackendID)
	m.Namespace = serverOr(b.Namespace, m.Namespace)
	m.TenantID = types.StringValue(b.TenantID)
	m.BucketName = types.StringPointerValue(b.BucketName)
	m.Endpoint = types.StringPointerValue(b.Endpoint)
	m.Region = types.StringPointerValue(b.Region)
	m.SecretRef = types.StringPointerValue(b.SecretRef)
	m.State = types.StringValue(b.State)
}

func (r *bucketResource) Create(ctx context.Context, req resource.CreateRequest, resp *resource.CreateResponse) {
	var m bucketModel
	resp.Diagnostics.Append(req.Plan.Get(ctx, &m)...)
	if resp.Diagnostics.HasError() {
		return
	}
	a, err := r.data.client.CreateBucket(ctx, atlas.CreateBucketRequest{
		Name:         m.Name.ValueString(),
		BackendID:    knownString(m.BackendID).ValueString(),
		Namespace:    knownString(m.Namespace).ValueString(),
		StorageClass: m.StorageClass.ValueString(),
		MaxObjects:   m.MaxObjects.ValueInt64Pointer(),
		MaxSize:      m.MaxSize.ValueString(),
		ObjectLock:   m.ObjectLock.ValueBool(),
	})
	if err != nil {
		resp.Diagnostics.AddError("Create bucket", err.Error())
		return
	}
	id := a.Resource.BucketID
	if id == "" {
		resp.Diagnostics.AddError("Create bucket", "Atlas accepted the request but returned no bucket_id.")
		return
	}
	pending := m
	pending.ID = types.StringValue(id)
	pending.BackendID = knownString(m.BackendID)
	pending.Namespace = knownString(m.Namespace)
	pending.TenantID = types.StringNull()
	pending.BucketName = types.StringNull()
	pending.Endpoint = types.StringNull()
	pending.Region = types.StringNull()
	pending.SecretRef = types.StringNull()
	pending.State = types.StringNull()
	resp.Diagnostics.Append(resp.State.Set(ctx, &pending)...)
	if err := r.data.wait(ctx, a); err != nil {
		resp.Diagnostics.AddError("Create bucket", err.Error())
		return
	}
	b, err := r.data.client.GetBucket(ctx, id)
	if err != nil {
		resp.Diagnostics.AddError("Read created bucket", err.Error())
		return
	}
	m.apply(b)
	resp.Diagnostics.Append(resp.State.Set(ctx, &m)...)
}

func (r *bucketResource) Read(ctx context.Context, req resource.ReadRequest, resp *resource.ReadResponse) {
	var m bucketModel
	resp.Diagnostics.Append(req.State.Get(ctx, &m)...)
	if resp.Diagnostics.HasError() {
		return
	}
	b, err := r.data.client.GetBucket(ctx, m.ID.ValueString())
	if isGone(err) {
		resp.State.RemoveResource(ctx)
		return
	}
	if err != nil {
		resp.Diagnostics.AddError("Read bucket", err.Error())
		return
	}
	m.apply(b)
	resp.Diagnostics.Append(resp.State.Set(ctx, &m)...)
}

// Update only records force_destroy and create-only arguments.
func (r *bucketResource) Update(ctx context.Context, req resource.UpdateRequest, resp *resource.UpdateResponse) {
	var m bucketModel
	resp.Diagnostics.Append(req.Plan.Get(ctx, &m)...)
	if resp.Diagnostics.HasError() {
		return
	}
	b, err := r.data.client.GetBucket(ctx, m.ID.ValueString())
	if err != nil {
		resp.Diagnostics.AddError("Read bucket", err.Error())
		return
	}
	m.apply(b)
	resp.Diagnostics.Append(resp.State.Set(ctx, &m)...)
}

func (r *bucketResource) Delete(ctx context.Context, req resource.DeleteRequest, resp *resource.DeleteResponse) {
	var m bucketModel
	resp.Diagnostics.Append(req.State.Get(ctx, &m)...)
	if resp.Diagnostics.HasError() {
		return
	}
	a, err := r.data.client.DeleteBucket(ctx, m.ID.ValueString(), m.ForceDestroy.ValueBool())
	if isGone(err) {
		return
	}
	if err == nil {
		err = r.data.wait(ctx, a)
	}
	if err != nil {
		resp.Diagnostics.AddError("Delete bucket", err.Error())
	}
}

func (r *bucketResource) ImportState(ctx context.Context, req resource.ImportStateRequest, resp *resource.ImportStateResponse) {
	resource.ImportStatePassthroughID(ctx, path.Root("id"), req, resp)
}
