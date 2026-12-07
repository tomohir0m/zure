C     1D heat equation, explicit FTCS (stable)
      PROGRAM HEAT
      IMPLICIT DOUBLE PRECISION (A-H,O-Z)
      PARAMETER (NX=51, NSTEP=2000)
      DIMENSION U(NX), UN(NX)
      REAL T0, T1
      CALL CPU_TIME(T0)
      PI = 4.0D0*ATAN(1.0D0)
      DX = 1.0D0/DBLE(NX-1)
      R  = 0.4D0
      DO 10 I = 1, NX
         U(I) = SIN(PI*DBLE(I-1)*DX)
   10 CONTINUE
      U(1)  = 0.0D0
      U(NX) = 0.0D0
      DO 20 N = 1, NSTEP
         CALL STEP(U, UN, NX, R)
         IF (MOD(N,500) .EQ. 0) WRITE(*,100) N, (U(I), I=1,NX,10)
   20 CONTINUE
      CALL CPU_TIME(T1)
      WRITE(*,*) 'elapsed', T1-T0
  100 FORMAT(I6,6ES24.15)
      END

      SUBROUTINE STEP(U, UN, NX, R)
      IMPLICIT DOUBLE PRECISION (A-H,O-Z)
      DIMENSION U(NX), UN(NX)
      DO 10 I = 2, NX-1
         UN(I) = U(I) + R*(U(I+1) - 2.0D0*U(I) + U(I-1))
   10 CONTINUE
      DO 20 I = 2, NX-1
         U(I) = UN(I)
   20 CONTINUE
      RETURN
      END
