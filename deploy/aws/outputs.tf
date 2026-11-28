output "alb_dns_name" {
  value = aws_lb.public.dns_name
}

output "alb_zone_id" {
  value = aws_lb.public.zone_id
}

output "target_group_arn" {
  value = aws_lb_target_group.app.arn
}

output "app_instance_ids" {
  value = { for key, instance in aws_instance.app : key => instance.id }
}

output "db_host" {
  value = aws_db_instance.main.address
}

output "db_admin_secret_arn" {
  value = aws_db_instance.main.master_user_secret[0].secret_arn
}

output "bucket" {
  value = aws_s3_bucket.files.id
}
