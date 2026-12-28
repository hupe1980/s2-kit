+++
title = "PowerForecastElement"
description = "Specifies power forecast values valid for a duration. PowerForecastElement in the S2 energy flexibility standard: fields, types and which are required."
[extra]
seo_title = "PowerForecastElement — S2 data model"
generated = true
+++

Specifies power forecast values valid for a duration.

| Field | Type | Required | Description |
|---|---|---|---|
| `duration` | `Duration` | **yes** | Duration of this `PowerForecastElement`. |
| `power_values` | `PowerForecastValue[]` | **yes** | The values of power that are expected for the given period of time. There must be at least one `PowerForecastValue`, and at most one `PowerForecastValue` per `CommodityQuantity`. |
