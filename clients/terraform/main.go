// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0

// Command terraform-provider-atlas is the Terraform provider for the Atlas
// storage control plane.
package main

import (
	"context"
	"flag"
	"log"

	"github.com/hashicorp/terraform-plugin-framework/providerserver"

	"github.com/zyvorai/atlas/clients/terraform/internal/provider"
)

// version is set with -ldflags "-X main.version=..." at build time.
var version = "dev"

func main() {
	debug := flag.Bool("debug", false, "run with support for debuggers such as delve")
	flag.Parse()

	err := providerserver.Serve(context.Background(), provider.New(version), providerserver.ServeOpts{
		Address: "registry.terraform.io/zyvorai/atlas",
		Debug:   *debug,
	})
	if err != nil {
		log.Fatal(err)
	}
}
