+++
title = "Role"
description = "Describes that a resource can consume, produce or store a commodity. Role in the S2 energy flexibility standard: fields, types and which are required."
[extra]
seo_title = "Role — S2 data model"
generated = true
+++

Describes that a resource can consume, produce or store a commodity.

| Field | Type | Required | Description |
|---|---|---|---|
| `commodity` | `Commodity` | **yes** | The commodity being referred to. |
| `role` | `RoleType` | **yes** | Indicates whether the resourse can consume, produce or store the specified commodity. |
