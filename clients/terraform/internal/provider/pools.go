// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0

package provider

import (
	"context"
	"fmt"

	"github.com/hashicorp/terraform-plugin-framework/datasource"
	"github.com/hashicorp/terraform-plugin-framework/datasource/schema"
	"github.com/hashicorp/terraform-plugin-framework/types"

	atlas "github.com/zyvorai/atlas/clients/go"
)

var _ datasource.DataSourceWithConfigure = (*poolsDataSource)(nil)

type poolsDataSource struct{ data *providerData }

// NewPoolsDataSource returns the atlas_pools data source.
func NewPoolsDataSource() datasource.DataSource { return &poolsDataSource{} }

type poolsModel struct {
	Backend types.String `tfsdk:"backend"`
	Kind    types.String `tfsdk:"kind"`
	Pools   []poolModel  `tfsdk:"pools"`
}

type poolModel struct {
	ID          types.String `tfsdk:"id"`
	ClusterID   types.String `tfsdk:"cluster_id"`
	Name        types.String `tfsdk:"name"`
	Kind        types.String `tfsdk:"kind"`
	DeviceClass types.String `tfsdk:"device_class"`
	ReplicaSize types.Int64  `tfsdk:"replica_size"`
	UsedBytes   types.Int64  `tfsdk:"used_bytes"`
	MaxBytes    types.Int64  `tfsdk:"max_bytes"`
	Health      types.String `tfsdk:"health"`
}

func (d *poolsDataSource) Metadata(_ context.Context, req datasource.MetadataRequest, resp *datasource.MetadataResponse) {
	resp.TypeName = req.ProviderTypeName + "_pools"
}

func (d *poolsDataSource) Schema(_ context.Context, _ datasource.SchemaRequest, resp *datasource.SchemaResponse) {
	str := schema.StringAttribute{Computed: true}
	num := schema.Int64Attribute{Computed: true}
	resp.Schema = schema.Schema{
		Description: "Storage pools known to Atlas.",
		Attributes: map[string]schema.Attribute{
			"backend": schema.StringAttribute{Optional: true, Description: "Filter by backend id."},
			"kind":    schema.StringAttribute{Optional: true, Description: "Filter by pool kind, such as rbd."},
			"pools": schema.ListNestedAttribute{
				Computed: true,
				NestedObject: schema.NestedAttributeObject{Attributes: map[string]schema.Attribute{
					"id": str, "cluster_id": str, "name": str, "kind": str, "device_class": str,
					"replica_size": num, "used_bytes": num, "max_bytes": num, "health": str,
				}},
			},
		},
	}
}

func (d *poolsDataSource) Configure(_ context.Context, req datasource.ConfigureRequest, resp *datasource.ConfigureResponse) {
	if req.ProviderData == nil {
		return
	}
	data, ok := req.ProviderData.(*providerData)
	if !ok {
		resp.Diagnostics.AddError("Unexpected provider data", fmt.Sprintf("got %T", req.ProviderData))
		return
	}
	d.data = data
}

func (d *poolsDataSource) Read(ctx context.Context, req datasource.ReadRequest, resp *datasource.ReadResponse) {
	var m poolsModel
	resp.Diagnostics.Append(req.Config.Get(ctx, &m)...)
	if resp.Diagnostics.HasError() {
		return
	}
	pools, err := d.data.client.ListPools(ctx, atlas.PoolFilter{
		Backend: m.Backend.ValueString(), Kind: m.Kind.ValueString(),
	})
	if err != nil {
		resp.Diagnostics.AddError("List pools", err.Error())
		return
	}
	m.Pools = make([]poolModel, 0, len(pools))
	for _, p := range pools {
		m.Pools = append(m.Pools, poolModel{
			ID:          types.StringValue(p.ID),
			ClusterID:   types.StringValue(p.ClusterID),
			Name:        types.StringValue(p.Name),
			Kind:        types.StringValue(p.Kind),
			DeviceClass: types.StringPointerValue(p.DeviceClass),
			ReplicaSize: types.Int64PointerValue(p.ReplicaSize),
			UsedBytes:   types.Int64PointerValue(p.UsedBytes),
			MaxBytes:    types.Int64PointerValue(p.MaxBytes),
			Health:      types.StringValue(p.Health),
		})
	}
	resp.Diagnostics.Append(resp.State.Set(ctx, &m)...)
}
