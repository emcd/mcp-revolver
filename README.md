# mcp-revolver

[![Tests Status](https://github.com/emcd/mcp-revolver/actions/workflows/tester.yaml/badge.svg?branch=master&event=push)](https://github.com/emcd/mcp-revolver/actions/workflows/tester.yaml)
[![Project License](https://img.shields.io/badge/license-Apache--2.0-blue)](https://spdx.org/licenses/Apache-2.0.html)
[![Package Version](https://img.shields.io/crates/v/mcp-revolver)](https://crates.io/crates/mcp-revolver/)
[![Documentation](https://docs.rs/mcp-revolver/badge.svg)](https://docs.rs/mcp-revolver/)

Restartable stdio proxy for Model Context Protocol (MCP) servers.

`mcp-revolver` sits between an MCP client and an MCP stdio server during
development workflows, providing a `restart_server` capability without dropping
the client connection, with day-one support for SEP-2575 `server/discover` and
compatibility with `initialize`-first clients.

## Installation

Add the crate to your project:

```sh
cargo add mcp-revolver
```

Install the executable:

```sh
cargo install mcp-revolver
```

## Usage

Under active initial development; CLI invocation and proxy protocol details
will be documented as the initial implementation lands.

## Additional Badges

[![Last Commit](https://img.shields.io/github/last-commit/emcd/mcp-revolver)](https://github.com/emcd/mcp-revolver/)
[![Copier](https://img.shields.io/endpoint?url=https://raw.githubusercontent.com/copier-org/copier/master/img/badge/badge-grayscale-inverted-border-orange.json)](https://github.com/copier-org/copier)
[![pre-commit](https://img.shields.io/badge/pre--commit-enabled-brightgreen?logo=pre-commit)](https://github.com/pre-commit/pre-commit)
[![Downloads](https://img.shields.io/crates/d/mcp-revolver)](https://crates.io/crates/mcp-revolver/)

## Contribution

Contribution to this project is welcome! However, it must follow the [code of
conduct](https://emcd.github.io/documentation-common/v1/sphinx-html/common/conduct.html)
for the project.

Please file bug reports and feature requests in the [issue
tracker](https://github.com/emcd/mcp-revolver/issues) or submit
[pull requests](https://github.com/emcd/mcp-revolver/pulls) to
improve the source code or documentation.

For development guidance and standards, please see the [development
guide](https://emcd.github.io/documentation-common/v1/sphinx-html/common/contribution.html).

## License

This project is licensed under the terms of the Apache-2.0 license.
