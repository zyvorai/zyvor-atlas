// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0

package provider

import (
	"context"
	"fmt"

	"github.com/hashicorp/terraform-plugin-framework/path"
	"github.com/hashicorp/terraform-plugin-framework/resource"
	"github.com/hashicorp/terraform-plugin-framework/resource/schema"
	"github.com/hashicorp/terraform-plugin-framework/resource/schema/planmodifier"
	"github.com/hashicorp/terraform-plugin-framework/resource/schema/stringplanmodifier"
	"github.com/hashicorp/terraform-plugin-framework/types"
	"github.com/hashicorp/terraform-plugin-framework/types/basetypes"

	atlas "github.com/zyvorai/atlas/clients/go"
)

const mib = 1 << 20

var (
	_ resource.ResourceWithImportState    = (*volumeResource)(nil)
	_ resource.ResourceWithModifyPlan     = (*volumeResource)(nil)
	_ resource.ResourceWithValidateConfig = (*volumeResource)(nil)
)

type volumeResource struct{ base }

// NewVolumeResource returns the atlas_volume resource.
func NewVolumeResource() resource.Resource { return &volumeResource{} }

type volumeModel struct {
	ID              types.String `tfsdk:"id"`
	TenantID        types.String `tfsdk:"tenant_id"`
	Name            types.String `tfsdk:"name"`
	SizeBytes       types.Int64  `tfsdk:"size_bytes"`
	Kind            types.String `tfsdk:"kind"`
	Policy          types.String `tfsdk:"policy"`
	BackendID       types.String `tfsdk:"backend_id"`
	Namespace       types.String `tfsdk:"namespace"`
	StorageClass    types.String `tfsdk:"storage_class"`
	AccessMode      types.String `tfsdk:"access_mode"`
	VolumeMode      types.String `tfsdk:"volume_mode"`
	Owner           types.Object `tfsdk:"owner"`
	ForceDestroy    types.Bool   `tfsdk:"force_destroy"`
	State           types.String `tfsdk:"state"`
	BackendNativeID types.String `tfsdk:"backend_native_id"`
	PVCName         types.String `tfsdk:"pvc_name"`
	PoolID          types.String `tfsdk:"pool_id"`
}

type ownerModel struct {
	Product      types.String `tfsdk:"product"`
	ResourceType types.String `tfsdk:"resource_type"`
	ResourceID   types.String `tfsdk:"resource_id"`
	Role         types.String `tfsdk:"role"`
}

func (r *volumeResource) Metadata(_ context.Context, req resource.MetadataRequest, resp *resource.MetadataResponse) {
	resp.TypeName = req.ProviderTypeName + "_volume"
}

func (r *volumeResource) Schema(_ context.Context, _ resource.SchemaRequest, resp *resource.SchemaResponse) {
	createOnlyStr := []planmodifier.String{createOnlyString{}}
	optionalComputed := []planmodifier.String{
		stringplanmodifier.UseStateForUnknown(),
		stringplanmodifier.RequiresReplaceIfConfigured(),
	}
	resp.Schema = schema.Schema{
		Description: "A storage volume. Deleting it deletes its data.",
		Attributes: map[string]schema.Attribute{
			"id": schema.StringAttribute{Computed: true,
				PlanModifiers: []planmodifier.String{stringplanmodifier.UseStateForUnknown()}},
			"tenant_id": schema.StringAttribute{Required: true, PlanModifiers: createOnlyStr},
			"name": schema.StringAttribute{Required: true,
				Description:   "Lowercase RFC 1123 name.",
				PlanModifiers: []planmodifier.String{stringplanmodifier.RequiresReplace()}},
			"size_bytes": schema.Int64Attribute{Required: true,
				Description: "Size in bytes, a multiple of 1 MiB. Can grow in place, never shrink."},
			"kind": schema.StringAttribute{Optional: true, Computed: true,
				Description:   "block (server default) or filesystem. Cannot be set together with policy.",
				PlanModifiers: optionalComputed},
			"policy":     schema.StringAttribute{Optional: true, PlanModifiers: createOnlyStr},
			"backend_id": schema.StringAttribute{Optional: true, PlanModifiers: createOnlyStr},
			"namespace": schema.StringAttribute{Optional: true, Computed: true,
				PlanModifiers: optionalComputed},
			"storage_class": schema.StringAttribute{Optional: true, Computed: true,
				PlanModifiers: optionalComputed},
			"access_mode": schema.StringAttribute{Optional: true, PlanModifiers: createOnlyStr},
			"volume_mode": schema.StringAttribute{Optional: true, PlanModifiers: createOnlyStr},
			"owner": schema.SingleNestedAttribute{
				Optional:      true,
				PlanModifiers: []planmodifier.Object{createOnlyObject{}},
				Attributes: map[string]schema.Attribute{
					"product":       schema.StringAttribute{Required: true},
					"resource_type": schema.StringAttribute{Required: true},
					"resource_id":   schema.StringAttribute{Required: true},
					"role":          schema.StringAttribute{Optional: true},
				},
			},
			"force_destroy": schema.BoolAttribute{Optional: true,
				Description: "Send confirm=true on delete, required for production and database class volumes. Apply it before destroying."},
			"state":             schema.StringAttribute{Computed: true},
			"backend_native_id": schema.StringAttribute{Computed: true},
			"pvc_name":          schema.StringAttribute{Computed: true},
			"pool_id":           schema.StringAttribute{Computed: true},
		},
	}
}

func (r *volumeResource) ValidateConfig(ctx context.Context, req resource.ValidateConfigRequest, resp *resource.ValidateConfigResponse) {
	var m volumeModel
	resp.Diagnostics.Append(req.Config.Get(ctx, &m)...)
	if resp.Diagnostics.HasError() {
		return
	}
	if !m.Kind.IsNull() && !m.Policy.IsNull() {
		resp.Diagnostics.AddAttributeError(path.Root("kind"), "kind conflicts with policy",
			"A policy decides the volume kind, overriding the requested one. Set only one of them.")
	}
	if !m.SizeBytes.IsNull() && !m.SizeBytes.IsUnknown() {
		if n := m.SizeBytes.ValueInt64(); n <= 0 || n%mib != 0 {
			resp.Diagnostics.AddAttributeError(path.Root("size_bytes"), "Invalid size",
				"size_bytes must be a positive multiple of 1048576 (1 MiB).")
		}
	}
}

func (r *volumeResource) ModifyPlan(ctx context.Context, req resource.ModifyPlanRequest, resp *resource.ModifyPlanResponse) {
	if req.State.Raw.IsNull() || req.Plan.Raw.IsNull() {
		return
	}
	var state, plan volumeModel
	resp.Diagnostics.Append(req.State.Get(ctx, &state)...)
	resp.Diagnostics.Append(req.Plan.Get(ctx, &plan)...)
	if resp.Diagnostics.HasError() || plan.SizeBytes.IsUnknown() {
		return
	}
	// A shrink is refused rather than turned into a replacement, which would
	// silently destroy the data. A renamed volume is being replaced anyway.
	if plan.Name.Equal(state.Name) && plan.SizeBytes.ValueInt64() < state.SizeBytes.ValueInt64() {
		resp.Diagnostics.AddAttributeError(path.Root("size_bytes"), "Volumes cannot shrink",
			fmt.Sprintf("The volume is %d bytes. Atlas only expands volumes.", state.SizeBytes.ValueInt64()))
	}
}

func (m *volumeModel) apply(v atlas.Volume) {
	m.ID = types.StringValue(v.ID)
	// Discovery can rename a PVC-backed volume to its backend image name, so a
	// name already in state is kept. Only an import takes it from the server.
	if m.Name.IsNull() || m.Name.IsUnknown() {
		if v.PVCName != nil {
			m.Name = types.StringValue(*v.PVCName)
		} else {
			m.Name = types.StringValue(v.Name)
		}
	}
	m.SizeBytes = types.Int64Value(v.SizeBytes)
	if m.Kind.IsNull() || m.Kind.IsUnknown() {
		m.Kind = types.StringValue(v.Kind)
	}
	m.Namespace = serverOr(v.KubernetesNamespace, m.Namespace)
	m.StorageClass = serverOr(v.StorageClassName, m.StorageClass)
	m.State = types.StringValue(v.State)
	m.BackendNativeID = types.StringPointerValue(v.BackendNativeID)
	m.PVCName = types.StringPointerValue(v.PVCName)
	m.PoolID = types.StringPointerValue(v.PoolID)
}

// pending is the model with nothing unknown, as saved while a create job runs.
func (m volumeModel) pending(id string) volumeModel {
	m.ID = types.StringValue(id)
	m.Kind = knownString(m.Kind)
	m.Namespace = knownString(m.Namespace)
	m.StorageClass = knownString(m.StorageClass)
	m.State = types.StringNull()
	m.BackendNativeID = types.StringNull()
	m.PVCName = types.StringNull()
	m.PoolID = types.StringNull()
	return m
}

func (r *volumeResource) Create(ctx context.Context, req resource.CreateRequest, resp *resource.CreateResponse) {
	var m volumeModel
	resp.Diagnostics.Append(req.Plan.Get(ctx, &m)...)
	if resp.Diagnostics.HasError() {
		return
	}
	body := atlas.CreateVolumeRequest{
		TenantID:  m.TenantID.ValueString(),
		Name:      m.Name.ValueString(),
		SizeBytes: m.SizeBytes.ValueInt64(),
		Kind:      knownString(m.Kind).ValueString(),
		Policy:    m.Policy.ValueString(),
		Kubernetes: &atlas.KubernetesOpts{
			BackendID:    m.BackendID.ValueString(),
			Namespace:    knownString(m.Namespace).ValueString(),
			CreatePVC:    true,
			VolumeMode:   m.VolumeMode.ValueString(),
			StorageClass: knownString(m.StorageClass).ValueString(),
		},
	}
	if v := m.AccessMode.ValueString(); v != "" {
		body.Kubernetes.AccessModes = []string{v}
	}
	if !m.Owner.IsNull() {
		var o ownerModel
		resp.Diagnostics.Append(m.Owner.As(ctx, &o, basetypes.ObjectAsOptions{})...)
		if resp.Diagnostics.HasError() {
			return
		}
		body.Owner = &atlas.Owner{
			Product:      o.Product.ValueString(),
			ResourceType: o.ResourceType.ValueString(),
			ResourceID:   o.ResourceID.ValueString(),
			Role:         o.Role.ValueString(),
		}
	}
	a, err := r.data.client.CreateVolume(ctx, body)
	if err != nil {
		resp.Diagnostics.AddError("Create volume", err.Error())
		return
	}
	id := a.Resource.VolumeID
	if id == "" {
		resp.Diagnostics.AddError("Create volume", "Atlas accepted the request but returned no volume_id.")
		return
	}
	// Track the id before waiting, so a timeout or failure does not orphan it.
	pending := m.pending(id)
	resp.Diagnostics.Append(resp.State.Set(ctx, &pending)...)
	if err := r.data.wait(ctx, a); err != nil {
		resp.Diagnostics.AddError("Create volume", err.Error())
		return
	}
	v, err := r.data.client.GetVolume(ctx, id)
	if err != nil {
		resp.Diagnostics.AddError("Read created volume", err.Error())
		return
	}
	m.apply(v)
	resp.Diagnostics.Append(resp.State.Set(ctx, &m)...)
}

func (r *volumeResource) Read(ctx context.Context, req resource.ReadRequest, resp *resource.ReadResponse) {
	var m volumeModel
	resp.Diagnostics.Append(req.State.Get(ctx, &m)...)
	if resp.Diagnostics.HasError() {
		return
	}
	v, err := r.data.client.GetVolume(ctx, m.ID.ValueString())
	if isGone(err) {
		resp.State.RemoveResource(ctx)
		return
	}
	if err != nil {
		resp.Diagnostics.AddError("Read volume", err.Error())
		return
	}
	m.apply(v)
	resp.Diagnostics.Append(resp.State.Set(ctx, &m)...)
}

func (r *volumeResource) Update(ctx context.Context, req resource.UpdateRequest, resp *resource.UpdateResponse) {
	var state, plan volumeModel
	resp.Diagnostics.Append(req.State.Get(ctx, &state)...)
	resp.Diagnostics.Append(req.Plan.Get(ctx, &plan)...)
	if resp.Diagnostics.HasError() {
		return
	}
	id := state.ID.ValueString()
	if plan.SizeBytes.ValueInt64() > state.SizeBytes.ValueInt64() {
		a, err := r.data.client.ExpandVolume(ctx, id, plan.SizeBytes.ValueInt64())
		if err == nil {
			err = r.data.wait(ctx, a)
		}
		if err != nil {
			resp.Diagnostics.AddError("Expand volume", err.Error())
			return
		}
	}
	v, err := r.data.client.GetVolume(ctx, id)
	if err != nil {
		resp.Diagnostics.AddError("Read volume", err.Error())
		return
	}
	plan.apply(v)
	resp.Diagnostics.Append(resp.State.Set(ctx, &plan)...)
}

func (r *volumeResource) Delete(ctx context.Context, req resource.DeleteRequest, resp *resource.DeleteResponse) {
	var m volumeModel
	resp.Diagnostics.Append(req.State.Get(ctx, &m)...)
	if resp.Diagnostics.HasError() {
		return
	}
	del := r.data.client.DeleteVolume
	if m.ForceDestroy.ValueBool() {
		del = r.data.client.DeleteVolumeConfirmed
	}
	a, err := del(ctx, m.ID.ValueString())
	if isGone(err) {
		return
	}
	if err == nil {
		err = r.data.wait(ctx, a)
	}
	if err != nil {
		resp.Diagnostics.AddError("Delete volume", err.Error())
	}
}

func (r *volumeResource) ImportState(ctx context.Context, req resource.ImportStateRequest, resp *resource.ImportStateResponse) {
	resource.ImportStatePassthroughID(ctx, path.Root("id"), req, resp)
}
