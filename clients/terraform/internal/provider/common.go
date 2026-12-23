// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0

package provider

import (
	"context"
	"errors"
	"fmt"
	"time"

	"github.com/hashicorp/terraform-plugin-framework/resource"
	"github.com/hashicorp/terraform-plugin-framework/types"

	atlas "github.com/zyvorai/atlas/clients/go"
)

type providerData struct {
	client  *atlas.Client
	poll    time.Duration
	timeout time.Duration
}

// wait blocks until the job behind a write succeeds. A 202 only means the job
// was queued, so no write is reported as done before this returns nil.
func (d *providerData) wait(ctx context.Context, a atlas.Accepted) error {
	ctx, cancel := context.WithTimeout(ctx, d.timeout)
	defer cancel()
	_, err := d.client.Wait(ctx, a, d.poll)
	return err
}

// base carries the provider data of every resource.
type base struct{ data *providerData }

func (b *base) Configure(_ context.Context, req resource.ConfigureRequest, resp *resource.ConfigureResponse) {
	if req.ProviderData == nil {
		return
	}
	d, ok := req.ProviderData.(*providerData)
	if !ok {
		resp.Diagnostics.AddError("Unexpected provider data", fmt.Sprintf("got %T", req.ProviderData))
		return
	}
	b.data = d
}

// isGone reports whether Atlas itself says the object does not exist. A bare 404
// from a proxy or a wrong endpoint path must not drop resources from state.
func isGone(err error) bool {
	var ae *atlas.APIError
	return atlas.IsNotFound(err) && errors.As(err, &ae) && ae.Code == "NOT_FOUND"
}

// serverOr prefers the value the server reports. When it reports none, a known
// prior value is kept and an unknown one becomes null.
func serverOr(server *string, prior types.String) types.String {
	if server != nil {
		return types.StringValue(*server)
	}
	return knownString(prior)
}

func knownString(v types.String) types.String {
	if v.IsUnknown() {
		return types.StringNull()
	}
	return v
}
