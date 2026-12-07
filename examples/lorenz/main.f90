program lorenz
  use lorenz_m
  implicit none
  real(dp) :: s(3), dt
  integer :: n
  s = [1.0_dp, 1.0_dp, 1.0_dp]
  dt = 0.01_dp
  do n = 1, 5000
    call rk4(s, dt)
    if (mod(n, 500) == 0) write(*, '(I6,3ES25.16)') n, s
  end do
end program lorenz
