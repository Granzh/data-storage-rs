variable "name" {
  type        = string
  description = "Unique deployment label in this account and region."
  default     = "data-storage"
  validation {
    condition     = can(regex("^[a-z][a-z0-9-]{1,19}[a-z0-9]$", var.name))
    error_message = "Use 3–21 lowercase letters, digits, and interior hyphens, starting with a letter."
  }
}

variable "region" {
  type        = string
  description = "AWS region containing the certificate, ECR image, and runtime secret."
}

variable "availability_zones" {
  type        = list(string)
  description = "Exactly two distinct AZ names in the selected region."
  validation {
    condition     = length(var.availability_zones) == 2 && length(distinct(var.availability_zones)) == 2
    error_message = "Specify exactly two distinct availability zones."
  }
}

variable "domain" {
  type        = string
  description = "Public DNS hostname, without a scheme, port, or trailing dot."
  validation {
    condition     = can(regex("^[a-z0-9]([a-z0-9.-]*[a-z0-9])?\\.[a-z]{2,}$", var.domain))
    error_message = "Specify a lowercase public hostname such as files.example.com."
  }
}

variable "certificate_arn" {
  type        = string
  description = "ARN of an issued ACM certificate in this region covering domain."
}

variable "container_image" {
  type        = string
  description = "Same-account, same-region private ECR image, pinned by SHA-256 digest."
  validation {
    condition     = can(regex("^[0-9]{12}\\.dkr\\.ecr\\.[a-z0-9-]+\\.amazonaws\\.com/[a-z0-9][a-z0-9._/-]*@sha256:[a-f0-9]{64}$", var.container_image))
    error_message = "Specify a private ECR image URL pinned with @sha256:<64 lowercase hex digits>."
  }
}

variable "runtime_secret_arn" {
  type        = string
  description = "Full ARN of a separately managed Secrets Manager secret, with username and password JSON for the non-owner runtime database role."
}

variable "instance_type" {
  type        = string
  description = "x86_64 EC2 instance type for each application instance."
  default     = "t3.small"
}

variable "db_instance_class" {
  type        = string
  description = "RDS PostgreSQL instance class for the Multi-AZ primary and standby."
  default     = "db.t4g.small"
}

variable "enable_traffic" {
  type        = bool
  description = "Register both instances with the ALB only after the initial database bootstrap and migration."
  default     = false
}
