module lorenz_m
  implicit none
  integer, parameter :: dp = kind(1.0d0)
  real(dp), parameter :: sigma = 10.0_dp, rho = 28.0_dp, beta = 8.0_dp/3.0_dp
contains
  subroutine rhs(s, ds)
    real(dp), intent(in) :: s(3)
    real(dp), intent(out) :: ds(3)
    ds(1) = sigma*(s(2) - s(1))
    ds(2) = s(1)*(rho - s(3)) - s(2)
    ds(3) = s(1)*s(2) - beta*s(3)
  end subroutine rhs

  subroutine rk4(s, dt)
    real(dp), intent(inout) :: s(3)
    real(dp), intent(in) :: dt
    real(dp) :: k1(3), k2(3), k3(3), k4(3)
    call rhs(s, k1)
    call rhs(s + 0.5_dp*dt*k1, k2)
    call rhs(s + 0.5_dp*dt*k2, k3)
    call rhs(s + dt*k3, k4)
    s = s + dt/6.0_dp*(k1 + 2.0_dp*k2 + 2.0_dp*k3 + k4)
  end subroutine rk4
end module lorenz_m
