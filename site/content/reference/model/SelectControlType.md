+++
title = "SelectControlType"
description = "Activates a Control Type for this session. SelectControlType in the S2 energy flexibility standard: fields, types and which are required."
[extra]
seo_title = "SelectControlType — S2 data model"
generated = true
+++

Activates a Control Type for this session.

This message is sent by the CEM to activate a Control Type for this session. The activated control type must be supported by the Resource Manager (as indicated in `ResourceManagerDetails` received by the CEM).

| Field | Type | Required | Description |
|---|---|---|---|
| `control_type` | `ControlType` | **yes** | The Control Type to activate. |
| `message_id` | `ID` | **yes** | ID of this message. |
| `message_type` | `string` | **yes** | The string `"SelectControlType"`. |
