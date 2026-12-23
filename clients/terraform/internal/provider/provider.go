// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0

// Package provider implements the Atlas Terraform provider on top of the Go
// client in clients/go.
package provider

import (
	"context"
	"crypto/tls"
	"crypto/x509"
	"errors"
	"fmt"
	"net/http"
	"os"
	"time"

	"github.com/hashicorp/terraform-plugin-framework/datasource"
	"github.com/hashicorp/terraform-plugin-framework/provider"
	"github.com/hashicorp/terraform-plugin-framework/provider/schema"
	"github.com/hashicorp/terraform-plugin-framework/resource"
	"github.com/hashicorp/terraform-plugin-framework/types"

	atlas "github.com/zyvorai/atlas/clients/go"
)

const (
	defaultJobTimeout = 15 * time.Minute
	defaultPoll       = 2 * time.Second
)

type atlasProvider struct{ version string }

// New returns the provider factory.
func New(version string) func() provider.Provider {
	return func() provider.Provider { return &atlasProvider{version: version} }
}

type providerModel struct {
	Endpoint   types.String `tfsdk:"endpoint"`
	Token      types.String `tfsdk:"token"`
	CACertPEM  types.String `tfsdk:"ca_cert_pem"`
	JobTimeout types.String `tfsdk:"job_timeout"`
}

func (p *atlasProvider) Metadata(_ context.Context, _ provider.MetadataRequest, resp *provider.MetadataResponse) {
	resp.TypeName = "atlas"
	resp.Version = p.version
}

func (p *atlasProvider) Schema(_ context.Context, _ provider.SchemaRequest, resp *provider.SchemaResponse) {
	resp.Schema = schema.Schema{
		Description: "Manage storage through the Atlas control plane REST API.",
		Attributes: map[string]schema.Attribute{
			"endpoint": schema.StringAttribute{
				Optional:    true,
				Description: "Gateway URL, for example https://atlas.example:5110. Defaults to ATLAS_ENDPOINT.",
			},
			"token": schema.StringAttribute{
				Optional:    true,
				Sensitive:   true,
				Description: "Bearer JWT. Defaults to ATLAS_TOKEN. Destroying volumes needs the admin role.",
			},
			"ca_cert_pem": schema.StringAttribute{
				Optional:    true,
				Description: "PEM CA certificate to trust in addition to the system roots.",
			},
			"job_timeout": schema.StringAttribute{
				Optional:    true,
				Description: "How long to wait for one Atlas job, as a Go duration. Default 15m.",
			},
		},
	}
}

func (p *atlasProvider) Configure(ctx context.Context, req provider.ConfigureRequest, resp *provider.ConfigureResponse) {
	var m providerModel
	resp.Diagnostics.Append(req.Config.Get(ctx, &m)...)
	if resp.Diagnostics.HasError() {
		return
	}
	if m.Endpoint.IsUnknown() || m.Token.IsUnknown() || m.CACertPEM.IsUnknown() || m.JobTimeout.IsUnknown() {
		resp.Diagnostics.AddError("Unknown provider configuration",
			"Provider arguments must be known at plan time.")
		return
	}
	endpoint := m.Endpoint.ValueString()
	if endpoint == "" {
		endpoint = os.Getenv("ATLAS_ENDPOINT")
	}
	token := m.Token.ValueString()
	if token == "" {
		token = os.Getenv("ATLAS_TOKEN")
	}
	data, err := newProviderData(endpoint, token, m.CACertPEM.ValueString(), m.JobTimeout.ValueString(), p.version)
	if err != nil {
		resp.Diagnostics.AddError("Invalid Atlas provider configuration", err.Error())
		return
	}
	resp.ResourceData = data
	resp.DataSourceData = data
}

func newProviderData(endpoint, token, caPEM, jobTimeout, version string) (*providerData, error) {
	if endpoint == "" {
		return nil, errors.New("set endpoint or ATLAS_ENDPOINT")
	}
	timeout := defaultJobTimeout
	if jobTimeout != "" {
		d, err := time.ParseDuration(jobTimeout)
		if err != nil || d <= 0 {
			return nil, fmt.Errorf("job_timeout %q must be a positive duration such as 15m", jobTimeout)
		}
		timeout = d
	}
	opts := []atlas.Option{atlas.WithUserAgent("terraform-provider-atlas/" + version)}
	if token != "" {
		opts = append(opts, atlas.WithToken(token))
	}
	if caPEM != "" {
		roots, err := x509.SystemCertPool()
		if err != nil {
			roots = x509.NewCertPool()
		}
		if !roots.AppendCertsFromPEM([]byte(caPEM)) {
			return nil, errors.New("ca_cert_pem holds no PEM certificate")
		}
		transport := http.DefaultTransport.(*http.Transport).Clone()
		transport.TLSClientConfig = &tls.Config{RootCAs: roots, MinVersion: tls.VersionTLS12}
		opts = append(opts, atlas.WithHTTPClient(&http.Client{Timeout: 30 * time.Second, Transport: transport}))
	}
	c, err := atlas.New(endpoint, opts...)
	if err != nil {
		return nil, err
	}
	return &providerData{client: c, poll: defaultPoll, timeout: timeout}, nil
}

func (p *atlasProvider) Resources(context.Context) []func() resource.Resource {
	return []func() resource.Resource{
		NewVolumeResource,
		NewSnapshotResource,
		NewBucketResource,
		NewScheduleResource,
	}
}

func (p *atlasProvider) DataSources(context.Context) []func() datasource.DataSource {
	return []func() datasource.DataSource{NewPoolsDataSource}
}
