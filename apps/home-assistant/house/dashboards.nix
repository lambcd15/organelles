e:

let
  rows = entities: { type = "entities"; inherit entities; };
  titled = title: card: card // { inherit title; };
  history = entities: { type = "history-graph"; inherit entities; };
  hours = hours_to_show: card: card // { inherit hours_to_show; };
  statistics = days_to_show: entities: {
    type = "statistics-graph";
    chart_type = "line";
    period = "hour";
    stat_types = [ "mean" "min" "max" ];
    inherit days_to_show entities;
  };
  one = entity: { type = "entity"; inherit entity; };
  beside = cards: { type = "horizontal-stack"; inherit cards; };
  stacked = cards: { type = "vertical-stack"; inherit cards; };
  wide = card: card // { grid_options = { columns = 36; rows = "auto"; }; };
  button = entity: extra: { type = "button"; show_name = true; show_icon = true; inherit entity; } // extra;
  thermostat = hvac_modes: entity: {
    type = "thermostat";
    inherit entity;
    features = [ { type = "climate-hvac-modes"; inherit hvac_modes; } ];
  };
  ac = thermostat [ "off" "cool" "heat" "fan_only" "dry" ] e.ac;
  zone-row = { entity = e.ac-zone; name = "MyZone"; };
  forecast-card = entity: {
    type = "weather-forecast";
    inherit entity;
    show_current = true;
    show_forecast = true;
    forecast_type = "daily";
  };
  week = name: map (e.forecast name) [ 0 1 2 3 4 5 6 ];

  outside = e.observed "temp";
  external-ip = rows [ (e.router "external_ip") ];
  fan-buttons = names: beside (map ({ script, name }: button "script.${script}" {
    inherit name;
    tap_action.action = "toggle";
  }) names);
  fan-speeds = [
    { script = "ac_low"; name = "Low"; }
    { script = "ac_medium"; name = "Medium"; }
    { script = "ac_high"; name = "High"; }
  ];

  weather-chart = entity: options: forecast: {
    type = "custom:weather-chart-card";
    inherit entity;
    show_main = true;
    show_temperature = true;
    show_current_condition = true;
    show_attributes = true;
    show_time = true;
    show_humidity = true;
    show_pressure = true;
    show_wind_direction = true;
    show_wind_speed = true;
    show_sun = true;
    icons_size = 25;
    animated_icons = false;
    icon_style = "style1";
    forecast = {
      labels_font_size = "11";
      precip_bar_size = "100";
      style = "style2";
      condition_icons = true;
      round_temp = false;
      disable_animation = false;
    } // forecast;
  } // options;

  homebase = {
    title = "HomeBase";
    icon = "mdi:home-outline";
    views = [
      {
        title = "Home";
        type = "sidebar";
        cards = [
          (weather-chart e.weather {
            show_dew_point = true;
            show_visibility = true;
            autoscroll = true;
            use_12hour_format = false;
            units = { speed = "km/h"; pressure = "hPa"; };
            humid = e.observed "humidity";
            press = e.openweather "pressure";
            dew_point = e.observed "dew_point";
          } {
            type = "daily";
            number_of_forecasts = "10";
            precipitation_type = "probability";
            show_probability = true;
            show_wind_forecast = false;
          })
          (beside [
            (stacked [
              ac
              (one e.consumption)
              (one e.battery-soc)
              (one e.time-to-empty // { icon = "mdi:timelapse"; })
            ])
            (stacked [
              (history [ e.average-temperature outside ])
              (fan-buttons (fan-speeds ++ [ { script = "ac_auto"; name = "Auto"; } ]))
              (rows [ e.average-temperature ])
              external-ip
            ])
          ])
          (titled "Wind from direction specified"
            (history [ (e.forecast "short_text" 0) (e.observed "wind_speed_kilometre") (e.observed "wind_direction") ]))
          (hours 8 (history [
            e.consumption
            { entity = e.grid-power; name = "GoodWe Grid Power"; }
            e.pv-power
            e.battery-power
            e.load
          ]))
          (beside [
            (stacked [
              (button e.front-light { })
              (button e.lounge-light { })
              (button "script.heater_on_1hr" { })
            ])
            (thermostat [ "off" "heat" ] e.heater)
          ])
        ];
      }
      {
        title = "Advantage Air";
        path = "air-con";
        type = "sidebar";
        cards = [
          {
            type = "grid";
            square = false;
            columns = 6;
            cards = [ ac ] ++ map (thermostat [ "off" "heat_cool" ]) e.ac-zones ++ [ (titled "AC" (rows [ zone-row ])) ];
          }
          (hours 24 (history e.ac-temperatures))
          (statistics 30 [ e.average-temperature (e.openweather "temperature") outside ])
          (statistics 1 e.ac-temperatures)
          (history [ e.ac e.average-temperature outside ])
          (statistics 30 e.ac-temperatures)
          (titled "History" (hours 15 (history [
            e.average-temperature
            e.consumption
            e.pv-power
            e.battery-temperature
            e.inverter-temperature
          ])))
          (rows [ e.heater-threshold ])
        ];
      }
      {
        title = "Internet";
        path = "internet";
        type = "sidebar";
        cards = [
          (history [ (e.router "download_speed") (e.router "upload_speed") ])
          external-ip
          (hours 10 (history [ (e.adblock "average_processing_speed") ]))
        ];
      }
      {
        title = "Solar";
        path = "solar";
        type = "sidebar";
        cards = [
          (hours 24 (history [ e.consumption e.grid-power e.pv-power ]))
          (statistics 1 [ e.grid-power e.consumption e.pv-power ])
          (history [ e.ac ])
          (history [ (e.openweather "cloud_coverage") ])
          (statistics 24 [ e.grid-power e.consumption e.pv-power ])
          (beside [ (one e.battery-soc) (one e.real-soc) ])
          (history [ e.real-soc e.battery-soc ])
          (history [ e.front-illuminance ])
        ];
      }
      {
        title = "Bureau of Meteorology";
        path = "forecast";
        type = "sections";
        max_columns = 2;
        sections = [
          {
            type = "grid";
            column_span = 3;
            cards = [
              (weather-chart e.weather-hourly {
                use_12hour_format = true;
                autoscroll = false;
                day_date_size = "15";
                current_temp_size = "28";
                grid_options = { columns = "full"; rows = "auto"; };
              } {
                type = "hourly";
                number_of_forecasts = "12";
                precipitation_type = "rainfall";
                show_probability = false;
                show_wind_forecast = true;
              })
              (forecast-card e.weather // { grid_options = { columns = 36; rows = 4; }; })
              (titled "Detailed forecast" (wide (rows (week "extended_text"))))
              (titled "Fire danger" (wide (rows (week "fire_danger"))))
              (titled "Rain amount" (rows (week "rain_amount_range")))
              (titled "Chance of rain" (rows (week "rain_chance")))
              (wide (rows (week "uv_forecast")))
              (titled "Wind from direction specified" (wide (history (map e.observed [
                "wind_speed_kilometre"
                "wind_direction"
                "dew_point"
                "humidity"
                "temp"
                "rain_since_9am"
              ]))))
              (wide (history [ (e.openweather "cloud_coverage") ]))
              { type = "tile"; entity = e.weather-hourly; }
            ];
          }
          {
            type = "grid";
            column_span = 2;
            cards = [
              { type = "heading"; heading = "Rain radar"; }
              {
                type = "picture-entity";
                entity = e.radar;
                show_name = false;
                show_state = false;
                grid_options = { columns = 24; rows = "auto"; };
              }
            ];
          }
        ];
      }
    ];
  };

  overview = {
    title = "House overview";
    icon = "mdi:view-dashboard";
    views = [
      {
        title = "Home";
        path = "default_view";
        cards = [
          # How many people are home, without naming them
          (rows [ "zone.home" ])
          {
            type = "grid";
            square = false;
            columns = 1;
            cards = [ (titled "AC" (rows [ zone-row ])) ac ];
          }
          (titled "AdGuard Home" (rows [
            { entity = e.adblock-switch "filtering"; name = "Filtering"; }
            { entity = e.adblock-switch "parental_control"; name = "Parental control"; }
            { entity = e.adblock-switch "protection"; name = "Protection"; }
            { entity = e.adblock-switch "query_log"; name = "Query log"; }
            { entity = e.adblock-switch "safe_browsing"; name = "Safe browsing"; }
            { entity = e.adblock-switch "safe_search"; name = "Safe search"; }
            { entity = e.adblock "average_processing_speed"; name = "Average processing speed"; }
            { entity = e.adblock "dns_queries"; name = "DNS queries"; }
            { entity = e.adblock "dns_queries_blocked"; name = "DNS queries blocked"; }
            { entity = e.adblock "dns_queries_blocked_ratio"; name = "DNS queries blocked ratio"; }
            { entity = e.adblock "parental_control_blocked"; name = "Parental control blocked"; }
            { entity = e.adblock "safe_browsing_blocked"; name = "Safe browsing blocked"; }
            { entity = e.adblock "safe_searches_enforced"; name = "Safe searches enforced"; }
          ]))
          (titled "Router" (rows [
            { entity = e.router "download_speed"; name = "Download speed"; }
            { entity = e.router "upload_speed"; name = "Upload speed"; }
          ]))
          (history e.ac-temperatures)
          (stacked (map (entities: {
            type = "glance";
            show_name = false;
            inherit entities;
          }) [
            [ e.openweather-weather (e.openweather "pressure") (e.openweather "weather") (e.openweather "temperature") ]
            [ (e.openweather "uv_index") (e.openweather "wind_direction") (e.openweather "wind_speed") ]
          ]))
          (titled "Average House Temperature" (hours 24 (history [ e.average-temperature outside ] // {
            min_y_axis = 0;
            max_y_axis = 50;
          })))
          (history [ e.pv-power ])
          external-ip
          (fan-buttons fan-speeds)
          (titled "History" (hours 3841 (history [
            e.export-today
            e.consumption
            e.average-temperature
            outside
            e.import-total
            e.export-total
          ])))
        ];
      }
    ];
  };

  weather = {
    title = "Map and weather";
    icon = "mdi:map";
    views = [
      {
        title = "Map";
        icon = "mdi:map";
        type = "panel";
        cards = [ { type = "map"; auto_fit = true; entities = [ "zone.home" ]; } ];
      }
      {
        title = "Weather";
        path = "weather";
        cards = [
          (titled "OpenWeatherMap" (rows (map e.openweather [
            "cloud_coverage"
            "condition"
            "dew_point_temperature"
            "apparent_temperature"
            "humidity"
            "precipitation_kind"
            "pressure"
            "rain_intensity"
            "snow_intensity"
            "temperature"
            "uv_index"
            "visibility"
            "weather"
            "weather_code"
            "wind_direction"
            "wind_speed"
          ])))
          (forecast-card e.openweather-weather)
          (forecast-card e.weather)
          (history [ (e.observed "wind_speed_kilometre") ])
          (rows ([ e.weather ] ++ map (name: e.forecast name 1) [
            "astronomical_sunrise_time"
            "extended_text"
            "fire_danger"
            "rain_amount_range"
            "uv_category"
            "uv_forecast"
          ] ++ [ e.warnings ]))
        ];
      }
    ];
  };
in {
  "house-homebase" = homebase;
  "house-overview" = overview;
  "house-weather" = weather;
}
