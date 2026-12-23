// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0

package provider

import (
	"context"

	"github.com/hashicorp/terraform-plugin-framework/path"
	"github.com/hashicorp/terraform-plugin-framework/resource/schema/planmodifier"
)

// Some create arguments are never returned by the API (a volume's policy, a
// bucket's quota, ...), so after an import they are null in state. Replacing the
// resource then would destroy data. These modifiers replace only when a value
// that is in state changes; setting one that is null in state records it without
// applying it, and says so.

const createOnlyDescription = "Create-only. A change replaces the resource; " +
	"adding it to an existing or imported resource records it without applying it."

func notApplied(p path.Path) (path.Path, string, string) {
	return p, "Argument recorded but not applied",
		"The Atlas API cannot read back or change this argument. It is stored in state only. " +
			"Use `terraform apply -replace=ADDRESS` if the resource must be created with it."
}

type createOnly struct{}

func (createOnly) Description(context.Context) string         { return createOnlyDescription }
func (createOnly) MarkdownDescription(context.Context) string { return createOnlyDescription }

type createOnlyString struct{ createOnly }

func (createOnlyString) PlanModifyString(_ context.Context, req planmodifier.StringRequest, resp *planmodifier.StringResponse) {
	if req.State.Raw.IsNull() || req.Plan.Raw.IsNull() || req.PlanValue.Equal(req.StateValue) {
		return
	}
	if req.StateValue.IsNull() {
		resp.Diagnostics.AddAttributeWarning(notApplied(req.Path))
		return
	}
	resp.RequiresReplace = true
}

type createOnlyInt64 struct{ createOnly }

func (createOnlyInt64) PlanModifyInt64(_ context.Context, req planmodifier.Int64Request, resp *planmodifier.Int64Response) {
	if req.State.Raw.IsNull() || req.Plan.Raw.IsNull() || req.PlanValue.Equal(req.StateValue) {
		return
	}
	if req.StateValue.IsNull() {
		resp.Diagnostics.AddAttributeWarning(notApplied(req.Path))
		return
	}
	resp.RequiresReplace = true
}

type createOnlyBool struct{ createOnly }

func (createOnlyBool) PlanModifyBool(_ context.Context, req planmodifier.BoolRequest, resp *planmodifier.BoolResponse) {
	if req.State.Raw.IsNull() || req.Plan.Raw.IsNull() || req.PlanValue.Equal(req.StateValue) {
		return
	}
	if req.StateValue.IsNull() {
		resp.Diagnostics.AddAttributeWarning(notApplied(req.Path))
		return
	}
	resp.RequiresReplace = true
}

type createOnlyObject struct{ createOnly }

func (createOnlyObject) PlanModifyObject(_ context.Context, req planmodifier.ObjectRequest, resp *planmodifier.ObjectResponse) {
	if req.State.Raw.IsNull() || req.Plan.Raw.IsNull() || req.PlanValue.Equal(req.StateValue) {
		return
	}
	if req.StateValue.IsNull() {
		resp.Diagnostics.AddAttributeWarning(notApplied(req.Path))
		return
	}
	resp.RequiresReplace = true
}
