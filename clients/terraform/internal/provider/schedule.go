// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0

package provider

import (
	"context"

	"github.com/hashicorp/terraform-plugin-framework/path"
	"github.com/hashicorp/terraform-plugin-framework/resource"
	"github.com/hashicorp/terraform-plugin-framework/resource/schema"
	"github.com/hashicorp/terraform-plugin-framework/resource/schema/int64default"
	"github.com/hashicorp/terraform-plugin-framework/resource/schema/int64planmodifier"
	"github.com/hashicorp/terraform-plugin-framework/resource/schema/planmodifier"
	"github.com/hashicorp/terraform-plugin-framework/resource/schema/stringdefault"
	"github.com/hashicorp/terraform-plugin-framework/resource/schema/stringplanmodifier"
	"github.com/hashicorp/terraform-plugin-framework/types"

	atlas "github.com/zyvorai/atlas/clients/go"
)

var _ resource.ResourceWithImportState = (*scheduleResource)(nil)

type scheduleResource struct{ base }

// NewScheduleResource returns the atlas_snapshot_schedule resource.
func NewScheduleResource() resource.Resource { return &scheduleResource{} }

type scheduleModel struct {
	ID           types.String `tfsdk:"id"`
	VolumeID     types.String `tfsdk:"volume_id"`
	IntervalSecs types.Int64  `tfsdk:"interval_secs"`
	Keep         types.Int64  `tfsdk:"keep"`
	Kind         types.String `tfsdk:"kind"`
	BucketID     types.String `tfsdk:"bucket_id"`
	Mode         types.String `tfsdk:"mode"`
	TenantID     types.String `tfsdk:"tenant_id"`
	Enabled      types.Bool   `tfsdk:"enabled"`
}

func (r *scheduleResource) Metadata(_ context.Context, req resource.MetadataRequest, resp *resource.MetadataResponse) {
	resp.TypeName = req.ProviderTypeName + "_snapshot_schedule"
}

func (r *scheduleResource) Schema(_ context.Context, _ resource.SchemaRequest, resp *resource.SchemaResponse) {
	replace := []planmodifier.String{stringplanmodifier.RequiresReplace()}
	resp.Schema = schema.Schema{
		Description: "A recurring snapshot or backup of a PVC-backed volume. Atlas cannot edit a schedule.",
		Attributes: map[string]schema.Attribute{
			"id": schema.StringAttribute{Computed: true,
				PlanModifiers: []planmodifier.String{stringplanmodifier.UseStateForUnknown()}},
			"volume_id": schema.StringAttribute{Required: true, PlanModifiers: replace},
			"interval_secs": schema.Int64Attribute{Required: true,
				PlanModifiers: []planmodifier.Int64{int64planmodifier.RequiresReplace()}},
			"keep": schema.Int64Attribute{Optional: true, Computed: true,
				Default:       int64default.StaticInt64(0),
				Description:   "Newest scheduled copies to retain; 0 keeps all.",
				PlanModifiers: []planmodifier.Int64{int64planmodifier.RequiresReplace()}},
			"kind": schema.StringAttribute{Optional: true, Computed: true,
				Default:       stringdefault.StaticString("snapshot"),
				Description:   "snapshot or backup.",
				PlanModifiers: replace},
			"bucket_id": schema.StringAttribute{Optional: true, PlanModifiers: replace,
				Description: "Required for backup schedules."},
			"mode": schema.StringAttribute{Optional: true, Computed: true,
				Description: "Backup mode: manifest (default) or data.",
				PlanModifiers: []planmodifier.String{
					stringplanmodifier.UseStateForUnknown(),
					stringplanmodifier.RequiresReplaceIfConfigured(),
				}},
			"tenant_id": schema.StringAttribute{Computed: true},
			"enabled":   schema.BoolAttribute{Computed: true},
		},
	}
}

func (m *scheduleModel) apply(s atlas.Schedule) {
	m.ID = types.StringValue(s.ID)
	m.VolumeID = types.StringValue(s.VolumeID)
	m.IntervalSecs = types.Int64Value(s.IntervalSecs)
	m.Keep = types.Int64Value(s.Keep)
	m.Kind = types.StringValue(s.Kind)
	m.BucketID = types.StringPointerValue(s.BucketID)
	m.Mode = types.StringValue(s.Mode)
	m.TenantID = types.StringValue(s.TenantID)
	m.Enabled = types.BoolValue(s.Enabled)
}

func (r *scheduleResource) Create(ctx context.Context, req resource.CreateRequest, resp *resource.CreateResponse) {
	var m scheduleModel
	resp.Diagnostics.Append(req.Plan.Get(ctx, &m)...)
	if resp.Diagnostics.HasError() {
		return
	}
	s, err := r.data.client.CreateSchedule(ctx, m.VolumeID.ValueString(), atlas.ScheduleRequest{
		IntervalSecs: m.IntervalSecs.ValueInt64(),
		Keep:         m.Keep.ValueInt64(),
		Kind:         m.Kind.ValueString(),
		BucketID:     m.BucketID.ValueString(),
		Mode:         knownString(m.Mode).ValueString(),
	})
	if err != nil {
		resp.Diagnostics.AddError("Create snapshot schedule", err.Error())
		return
	}
	m.apply(s)
	resp.Diagnostics.Append(resp.State.Set(ctx, &m)...)
}

func (r *scheduleResource) Read(ctx context.Context, req resource.ReadRequest, resp *resource.ReadResponse) {
	var m scheduleModel
	resp.Diagnostics.Append(req.State.Get(ctx, &m)...)
	if resp.Diagnostics.HasError() {
		return
	}
	// The API has no get-by-id route. volume_id is null right after an import.
	all, err := r.data.client.ListSchedules(ctx, m.VolumeID.ValueString())
	if err != nil {
		resp.Diagnostics.AddError("Read snapshot schedule", err.Error())
		return
	}
	for _, s := range all {
		if s.ID == m.ID.ValueString() {
			m.apply(s)
			resp.Diagnostics.Append(resp.State.Set(ctx, &m)...)
			return
		}
	}
	resp.State.RemoveResource(ctx)
}

// Update is unreachable: every argument requires replacement.
func (r *scheduleResource) Update(_ context.Context, _ resource.UpdateRequest, resp *resource.UpdateResponse) {
	resp.Diagnostics.AddError("Update not supported", "Atlas cannot edit a snapshot schedule.")
}

func (r *scheduleResource) Delete(ctx context.Context, req resource.DeleteRequest, resp *resource.DeleteResponse) {
	var m scheduleModel
	resp.Diagnostics.Append(req.State.Get(ctx, &m)...)
	if resp.Diagnostics.HasError() {
		return
	}
	if err := r.data.client.DeleteSchedule(ctx, m.ID.ValueString()); err != nil && !isGone(err) {
		resp.Diagnostics.AddError("Delete snapshot schedule", err.Error())
	}
}

func (r *scheduleResource) ImportState(ctx context.Context, req resource.ImportStateRequest, resp *resource.ImportStateResponse) {
	resource.ImportStatePassthroughID(ctx, path.Root("id"), req, resp)
}
