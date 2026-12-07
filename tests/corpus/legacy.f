      PROGRAM LEG
      DOUBLE PRECISION A(100), W(100), S
      DOUBLE PRECISION SQ
      EXTERNAL SQ
      COMMON /BLK/ S
      INTEGER I, N
      N = 100
      DO 10 I = 1, N
         A(I) = DBLE(I) / 7D0
   10 CONTINUE
      CALL SMOOTH(A, W, N)
      CALL PASSON(SQ, A(3))
      S = 0D0
!$OMP PARALLEL DO
      DO 20 I = 1, N
         CALL ACC(A(I))
   20 CONTINUE
!$OMP END PARALLEL DO
      CALL TOTAL(A, N)
      CALL INIT(A, N); CALL TOTAL(A, N)
      WRITE (*, '(3F14.6)') S, A(1), A(N)
      END

      SUBROUTINE SMOOTH(A, W, N)
C     W is an output-only work array: garbage on entry
      INTEGER N, I
      DOUBLE PRECISION A(N), W(N)
      DO 10 I = 2, N - 1
         W(I) = 0.25D0*A(I-1) + 0.5D0*A(I) + 0.25D0*A(I+1)
   10 CONTINUE
      W(1) = A(1)
      W(N) = A(N)
      DO 20 I = 1, N
         A(I) = W(I)
   20 CONTINUE
      IF (N .LT. 3) RETURN
      END

      SUBROUTINE PASSON(FN, X)
      INTERFACE
         DOUBLE PRECISION FUNCTION FN(Y)
         DOUBLE PRECISION Y
         END FUNCTION
      END INTERFACE
      DOUBLE PRECISION X
      CALL APPLY1(FN, X)
      END

      SUBROUTINE APPLY1(F, X)
      DOUBLE PRECISION F, X
      EXTERNAL F
      X = F(X)
      END

      DOUBLE PRECISION FUNCTION SQ(Y)
      DOUBLE PRECISION Y
      SQ = Y * Y
      END

      SUBROUTINE ACC(V)
      DOUBLE PRECISION V, S
      COMMON /BLK/ S
!$OMP ATOMIC
      S = S + V
      END

      SUBROUTINE TOTAL(A, N)
      INTEGER N, I
      DOUBLE PRECISION A(N), T
      T = 0D0
      DO 10 I = 1, N
         T = T + A(I)
   10 CONTINUE
      A(1) = T
      RETURN
      ENTRY INIT(A, N)
      DO 20 I = 1, N
         A(I) = 1D0 / DBLE(I)
   20 CONTINUE
      END
