variable "image" {
  type = string
  validation {
    condition     = regex_replace(var.image, "^ghcr[.]io/nicarex/timetablebot@sha256:[0-9a-f]{64}$", "") == "" && var.image != ""
    error_message = "Use the immutable TimetableBot release digest."
  }
}

job "timebot-rust" {
  datacenters = ["home"]
  type        = "service"

  constraint {
    attribute = "${meta.timebot_data}"
    value     = "true"
  }

  group "bot" {
    count = 1
    network {
      mode = "host"
      port "ready" {
        static       = 18447
        host_network = "loopback"
      }
    }
    update {
      max_parallel      = 1
      canary            = 0
      health_check      = "checks"
      min_healthy_time  = "30s"
      healthy_deadline  = "3m"
      progress_deadline = "5m"
      auto_revert       = true
    }
    restart {
      attempts = 2
      interval = "5m"
      delay    = "15s"
      mode     = "fail"
    }
    task "bot" {
      driver         = "docker"
      kill_timeout   = "30s"
      shutdown_delay = "5s"
      config {
        image        = var.image
        args         = ["serve"]
        network_mode = "host"
        volumes      = ["/opt/nomad/timebot-rust/data:/data"]
      }
      env {
        TIMETABLE_HEALTH_PORT = "${NOMAD_PORT_ready}"
        OTEL_EXPORTER_OTLP_TRACES_ENDPOINT = "http://127.0.0.1:4318/v1/traces"
      }
      service {
        name     = "timebot-rust"
        provider = "nomad"
        port     = "ready"
        check {
          name     = "snapshot"
          type     = "http"
          path     = "/ready"
          interval = "10s"
          timeout  = "3s"
          check_restart {
            limit = 6
            grace = "45s"
          }
        }
      }
      resources {
        cpu    = 2000
        memory = 4096
      }
      template {
        destination          = "secrets/bot.env"
        env                  = true
        perms                = "0600"
        error_on_missing_key = true
        data                 = <<EOH
{{ with nomadVar "nomad/jobs/timebot-rust" }}
TELEGRAM_TOKEN={{ .tg_token | toJSON }}
VK_GROUP_ID={{ .vk_group_id | toJSON }}
VK_TOKEN={{ .vk_group_token | toJSON }}
DISCORD_TOKEN={{ .discord_token | toJSON }}
IMAP_HOST={{ .imap_server | toJSON }}
SMTP_HOST={{ .smtp_server | toJSON }}
MAIL_USERNAME={{ .mail_username | toJSON }}
MAIL_PASSWORD={{ .mail_password | toJSON }}
CSV_LABEL_FILE_COUNT={{ .csv_label_file_count | toJSON }}
{{ end }}
EOH
      }
    }
  }
}
