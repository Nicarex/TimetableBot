job "timebot-jaeger" {
  datacenters = ["home"]
  type = "service"
  constraint {
    attribute = "${meta.timebot_data}"
    value = "true"
  }
  group "jaeger" {
    count = 1
    network {
      mode = "host"
      port "query" {
        static = 16686
      }
      port "otlp" {
        static = 4318
        host_network = "loopback"
      }
      port "grpc" {
        static = 16685
        host_network = "loopback"
      }
    }
    task "jaeger" {
      driver = "docker"
      shutdown_delay = "2s"
      config {
        image = "jaegertracing/jaeger@sha256:3823829974ccfc2485d2e48b165579091f32295022ae80ca49704e2f4834116e"
        network_mode = "host"
        volumes = ["/opt/nomad/timebot-jaeger:/storage"]
        args = ["--config", "/local/config.yaml"]
      }
      resources {
        cpu = 1000
        memory = 2362
      }
      env {
        GOMEMLIMIT          = "1550MiB"
        OTEL_TRACES_SAMPLER = "always_off"
      }
      service {
        name = "timebot-jaeger"
        provider = "nomad"
        port = "query"
        check {
          name = "query"
          type = "http"
          path = "/api/v3/services"
          interval = "15s"
          timeout = "4s"
        }
      }
      template {
        destination = "local/config.yaml"
        data = <<YAML
service:
  extensions: [jaeger_storage, jaeger_query]
  pipelines:
    traces:
      receivers: [otlp]
      processors: [batch]
      exporters: [jaeger_storage_exporter]
  telemetry:
    metrics:
      level: none
extensions:
  jaeger_query:
    storage:
      traces: local
    http:
      endpoint: 0.0.0.0:16686
    grpc:
      endpoint: 127.0.0.1:16685
  jaeger_storage:
    backends:
      local:
        badger:
          directories:
            keys: /storage
            values: /storage
          ephemeral: false
          ttl:
            spans: 168h
receivers:
  otlp:
    protocols:
      http:
        endpoint: 127.0.0.1:4318
processors:
  batch:
    timeout: 1s
exporters:
  jaeger_storage_exporter:
    trace_storage: local
YAML
      }
    }
  }
}
